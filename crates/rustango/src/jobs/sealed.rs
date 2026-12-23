//! Sealed job payloads: what a database queue stores for a job whose
//! [`Job::PAYLOAD`] is [`PayloadCodec::Sealed`], and the one place that
//! turns a stored payload back into a job.
//!
//! Stored format, version 1 (`docs/stability.md`):
//! `{"$rustango_sealed":1,"kid":"<key id>","ct":"<base64 nonce ‖ ciphertext+tag>"}`.

use serde_json::Value;

use super::{Job, JobError, PayloadCodec};

/// The envelope's marker key; its value is the format version.
pub(crate) const MARKER: &str = "$rustango_sealed";
const VERSION: u64 = 1;

/// Fixed texts: a sealed job's `last_error` never quotes its payload.
const FORGED: &str = "sealed payload failed authentication";
const PLAIN_ROW: &str =
    "sealed job has a plain payload; not run, left for a release that runs plain rows";
const NEWER_FORMAT: &str = "sealed payload has an unknown format; left for a release that reads it";
const NO_KEY: &str = "RUSTANGO_SECRET_KEY is not set, so the sealed payload cannot be opened";
const OTHER_KEY: &str =
    "sealed payload is under a key this worker does not have; left for a worker that has it";
const UNDECODABLE: &str = "sealed payload does not decode as this job";

/// Whether `error` is one of the fixed texts above, bare or as [`JobError`]
/// shows it: these never quote the payload, so they stay readable.
#[cfg(feature = "jobs-postgres")]
pub(crate) fn is_fixed(error: &str) -> bool {
    [
        FORGED,
        PLAIN_ROW,
        NEWER_FORMAT,
        NO_KEY,
        OTHER_KEY,
        UNDECODABLE,
    ]
    .iter()
    .any(|t| {
        error == *t
            || error == JobError::Fatal((*t).to_owned()).to_string()
            || error == JobError::Retryable((*t).to_owned()).to_string()
    })
}

/// Sealed job names registered in this process, for `check --deploy`.
static REGISTERED: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Note a registered job when it is sealed.
pub(crate) fn note_registered<T: Job>() {
    if T::PAYLOAD == PayloadCodec::Sealed {
        REGISTERED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(T::NAME);
    }
}

/// What a sealed payload is bound to: its job kind, queue and tenant, so a
/// row cannot move to another kind, queue or tenant and still open.
#[cfg_attr(
    not(all(feature = "jobs-postgres", feature = "_aead")),
    allow(dead_code)
)]
#[derive(Clone)]
pub(crate) struct Aad(Vec<u8>);

#[cfg_attr(not(feature = "jobs-postgres"), allow(dead_code))]
impl Aad {
    /// `"rustango.job.v1" ‖ len‖name ‖ len‖queue-or-"" ‖ len‖tenant-id-or-""`,
    /// each length a big-endian `u32`, so no two inputs frame alike.
    pub(crate) fn new(name: &str, queue: Option<&str>, tenant: Option<i64>) -> Self {
        let tenant = tenant.map(|id| id.to_string()).unwrap_or_default();
        let mut out = b"rustango.job.v1".to_vec();
        for part in [name, queue.unwrap_or(""), &tenant] {
            let len = u32::try_from(part.len()).unwrap_or(u32::MAX);
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(part.as_bytes());
        }
        Self(out)
    }
}

/// A payload as a worker hands it to a handler.
pub(crate) enum Stored {
    /// The in-memory queue's own copy; never sealed.
    Memory(Value),
    /// A database row, opened under `aad` when the job is sealed.
    #[cfg_attr(not(feature = "jobs-postgres"), allow(dead_code))]
    Row { value: Value, aad: Aad },
}

/// No sealed job in a build that cannot seal: a compile error at the
/// `register` or enqueue that names it.
pub(crate) fn require_sealable<T: Job>() {
    #[cfg(not(feature = "_aead"))]
    const {
        assert!(
            !matches!(T::PAYLOAD, PayloadCodec::Sealed),
            "a job with `PAYLOAD = PayloadCodec::Sealed` needs a build that can seal: \
             enable the `email` feature"
        );
    }
}

/// `value` as a database queue stores `T`'s payload.
///
/// # Errors
/// [`JobError::Queue`] when a sealed job cannot be sealed: no key, or a
/// short one on the prod tier.
#[cfg_attr(not(feature = "jobs-postgres"), allow(dead_code))]
pub(crate) fn store<T: Job>(value: Value, aad: impl FnOnce() -> Aad) -> Result<Value, JobError> {
    require_sealable::<T>();
    match T::PAYLOAD {
        PayloadCodec::Sealed => seal(&value, &aad()),
        _ => Ok(value),
    }
}

/// `T` from `stored`. A sealed job opens a database row first: a row that
/// fails authentication is `Fatal`; a plain row, or a newer format, is
/// `Retryable` and never run, so a release that reads it can.
pub(crate) fn decode<T: Job>(stored: Stored) -> Result<T, JobError> {
    let sealed = T::PAYLOAD == PayloadCodec::Sealed;
    let value = match stored {
        Stored::Row { value, aad } if sealed => open(&value, &aad)?,
        Stored::Row { value, .. } | Stored::Memory(value) => value,
    };
    serde_json::from_value(value).map_err(|e| {
        // Retryable: during a rolling deploy the row may be another
        // release's shape, and a worker of that release can still run it.
        if sealed {
            JobError::Retryable(UNDECODABLE.to_owned())
        } else {
            JobError::Retryable(format!("payload decode: {e}"))
        }
    })
}

/// The key id of a sealed payload, read without opening it; `None` when plain.
#[cfg(all(feature = "admin", feature = "jobs-postgres"))]
pub(crate) fn sealed_key_id(value: &Value) -> Option<&str> {
    value.get(MARKER)?;
    Some(value.get("kid").and_then(Value::as_str).unwrap_or(""))
}

#[cfg(test)]
thread_local! {
    static OPENED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Payloads this test thread opened.
#[cfg(all(test, feature = "admin"))]
pub(crate) fn opened_here() -> usize {
    OPENED.with(std::cell::Cell::get)
}

/// What `on_dead_letter` gets for a sealed job: the marker, never the payload.
pub(crate) fn redacted() -> Value {
    serde_json::json!({ MARKER: 1 })
}

/// The envelope's key id and ciphertext; `Err` names why `value` is not a
/// v1 envelope.
fn envelope(value: &Value) -> Result<(&str, &str), JobError> {
    let Some(version) = value.get(MARKER) else {
        return Err(JobError::Retryable(PLAIN_ROW.to_owned()));
    };
    if version.as_u64() != Some(VERSION) {
        return Err(JobError::Retryable(NEWER_FORMAT.to_owned()));
    }
    let kid = value.get("kid").and_then(Value::as_str);
    let ct = value.get("ct").and_then(Value::as_str);
    kid.zip(ct)
        .ok_or_else(|| JobError::Fatal(FORGED.to_owned()))
}

/// The key an envelope's `kid` names, of the current and previous keys.
#[cfg(feature = "_aead")]
#[derive(Clone, Copy)]
enum Named<'a> {
    Current(&'a str),
    Previous(&'a str),
    /// Neither: another pod's key during a rotation, or none set.
    Unknown,
}

#[cfg(feature = "_aead")]
fn named<'a>(kid: &str, current: Option<&'a str>, previous: Option<&'a str>) -> Named<'a> {
    use crate::crypto::aead::key_id;
    match (current, previous) {
        (Some(c), _) if !c.trim().is_empty() && key_id(c) == kid => Named::Current(c),
        (_, Some(p)) if key_id(p) == kid => Named::Previous(p),
        _ => Named::Unknown,
    }
}

/// `ct` opened under the key `named` picked; `None` for an unknown key.
#[cfg(feature = "_aead")]
fn open_named(key: Named<'_>, ct: &str, aad: &Aad) -> Option<Result<Vec<u8>, ()>> {
    use crate::crypto::aead::{decrypt_either, decrypt_with};
    let opened = match key {
        Named::Current(k) => decrypt_with(Some(k), ct, &aad.0),
        // `decrypt_either` opens under a blank previous key too.
        Named::Previous(k) => decrypt_either(None, Some(k), ct, &aad.0),
        Named::Unknown => return None,
    };
    Some(opened.map_err(drop))
}

#[cfg(feature = "_aead")]
fn seal(value: &Value, aad: &Aad) -> Result<Value, JobError> {
    use crate::crypto::aead;
    if short_key_on_prod() {
        return Err(JobError::Queue(format!(
            "{} is shorter than {} bytes, so sealed jobs are refused on prod",
            aead::KEY_VAR,
            aead::MIN_KEY_LEN
        )));
    }
    let plain = serde_json::to_vec(value).map_err(|e| JobError::Queue(e.to_string()))?;
    let key = aead::env_key();
    let ct = aead::encrypt_with(key.as_deref(), &plain, &aad.0).map_err(|e| match e {
        aead::AeadError::MissingKey => JobError::Queue(format!(
            "{} is not set, so a sealed job cannot be queued",
            aead::KEY_VAR
        )),
        _ => JobError::Queue("sealing the job payload failed".to_owned()),
    })?;
    // `encrypt_with` refused a missing or blank key above.
    Ok(wrap(&aead::key_id(key.as_deref().unwrap_or_default()), ct))
}

/// A v1 envelope around `ct`, sealed under the key `kid` names.
#[cfg(feature = "_aead")]
fn wrap(kid: &str, ct: String) -> Value {
    serde_json::json!({ MARKER: VERSION, "kid": kid, "ct": ct })
}

/// A short key on the prod tier: sealing there is refused.
#[cfg(feature = "_aead")]
fn short_key_on_prod() -> bool {
    short_on_prod(
        crate::crypto::aead::key_status(),
        &crate::env::tier_from_env(),
    )
}

#[cfg(feature = "_aead")]
fn short_on_prod(status: crate::crypto::aead::KeyStatus, tier: &str) -> bool {
    status == crate::crypto::aead::KeyStatus::Short && crate::env::is_prod_tier(tier)
}

/// A stored payload, by the key that opens it.
#[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
pub(crate) enum Resealed {
    /// Not an envelope.
    Plain,
    Current,
    /// Opens only under the previous key; here sealed under the current one.
    Previous(Value),
    /// Neither key opens it, or a format this release does not read.
    Unreadable,
}

/// `value` sealed again under the current key when only the previous one opens it.
#[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
pub(crate) fn reseal(value: &Value, aad: &Aad) -> Resealed {
    use crate::crypto::aead;
    let previous = std::env::var(aead::PREVIOUS_KEY_VAR).ok();
    reseal_with(value, aad, aead::env_key().as_deref(), previous.as_deref())
}

#[cfg(all(feature = "jobs-postgres", feature = "_aead"))]
fn reseal_with(
    value: &Value,
    aad: &Aad,
    current: Option<&str>,
    previous: Option<&str>,
) -> Resealed {
    use crate::crypto::aead;
    let (kid, ct) = match envelope(value) {
        Ok(found) => found,
        Err(_) if value.get(MARKER).is_none() => return Resealed::Plain,
        Err(_) => return Resealed::Unreadable,
    };
    let key = named(kid, current, previous);
    match (key, open_named(key, ct, aad)) {
        (Named::Current(_), Some(Ok(_))) => Resealed::Current,
        (Named::Previous(_), Some(Ok(plain))) => {
            match (current, aead::encrypt_with(current, &plain, &aad.0)) {
                (Some(c), Ok(fresh)) => Resealed::Previous(wrap(&aead::key_id(c), fresh)),
                _ => Resealed::Unreadable,
            }
        }
        _ => Resealed::Unreadable,
    }
}

#[cfg(not(feature = "_aead"))]
fn seal(_: &Value, _: &Aad) -> Result<Value, JobError> {
    unreachable!("require_sealable refuses a sealed job at compile time")
}

/// Open only under the key the envelope names. A key this worker lacks is
/// a rotation in progress, not tampering, so the row waits for another worker.
#[cfg(feature = "_aead")]
fn open(value: &Value, aad: &Aad) -> Result<Value, JobError> {
    use crate::crypto::aead;
    #[cfg(test)]
    OPENED.with(|n| n.set(n.get() + 1));
    let previous = std::env::var(aead::PREVIOUS_KEY_VAR).ok();
    open_with(value, aad, aead::env_key().as_deref(), previous.as_deref())
}

#[cfg(feature = "_aead")]
fn open_with(
    value: &Value,
    aad: &Aad,
    current: Option<&str>,
    previous: Option<&str>,
) -> Result<Value, JobError> {
    let (kid, ct) = envelope(value)?;
    let key = named(kid, current, previous);
    let Some(opened) = open_named(key, ct, aad) else {
        let why = if current.is_none() && previous.is_none() {
            NO_KEY
        } else {
            OTHER_KEY
        };
        return Err(JobError::Retryable(why.to_owned()));
    };
    let plain = opened.map_err(|()| JobError::Fatal(FORGED.to_owned()))?;
    serde_json::from_slice(&plain).map_err(|_| JobError::Fatal(FORGED.to_owned()))
}

#[cfg(not(feature = "_aead"))]
fn open(value: &Value, _: &Aad) -> Result<Value, JobError> {
    #[cfg(test)]
    OPENED.with(|n| n.set(n.get() + 1));
    envelope(value)?;
    let _ = (NO_KEY, OTHER_KEY);
    unreachable!("require_sealable refuses a sealed job at compile time")
}

/// Why sealed jobs cannot be queued or run here: no key, or a short one on
/// prod. `refuse` on the prod tier, where boot stops on it.
#[cfg(feature = "jobs-postgres")]
pub(crate) struct KeyProblem {
    pub(crate) message: String,
    pub(crate) refuse: bool,
}

/// The [`KeyProblem`] of the first sealed job in `registry`.
#[cfg(feature = "jobs-postgres")]
pub(crate) fn key_problem(registry: &super::HandlerRegistry) -> Option<KeyProblem> {
    let message = sealed_key_problem(registry.sealed_job()?)?;
    Some(KeyProblem {
        message,
        refuse: crate::env::is_prod_tier(&crate::env::tier_from_env()),
    })
}

/// For `check --deploy`: a sealed job registered in this process with no
/// key, or a short one on prod.
#[cfg(feature = "jobs-postgres")]
pub(crate) fn deploy_key_problem() -> Option<String> {
    let registered = REGISTERED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    sealed_key_problem(registered.first()?)
}

#[cfg(feature = "jobs-postgres")]
fn sealed_key_problem(job: &str) -> Option<String> {
    #[cfg(feature = "_aead")]
    {
        use crate::crypto::aead::{key_status, KeyStatus, KEY_VAR, MIN_KEY_LEN};
        match key_status() {
            KeyStatus::Missing => Some(format!(
                "job `{job}` is sealed but {KEY_VAR} is not set: it cannot be queued or run"
            )),
            KeyStatus::Short if short_key_on_prod() => Some(format!(
                "job `{job}` is sealed but {KEY_VAR} is shorter than {MIN_KEY_LEN} bytes: \
                 prod refuses to queue it"
            )),
            _ => None,
        }
    }
    #[cfg(not(feature = "_aead"))]
    {
        let _ = job;
        None
    }
}

#[cfg(all(test, feature = "_aead"))]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Reset {
        link: String,
    }

    impl Job for Reset {
        const NAME: &'static str = "test:sealed_reset";
        const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
        async fn run(&self) -> Result<(), JobError> {
            Ok(())
        }
    }

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    struct Open {
        n: i32,
    }

    impl Job for Open {
        const NAME: &'static str = "test:sealed_open";
        async fn run(&self) -> Result<(), JobError> {
            Ok(())
        }
    }

    const SECRET: &str = "https://example.com/reset/s3cr3t-token";

    fn aad() -> Aad {
        Aad::new(Reset::NAME, Some("mail"), Some(7))
    }

    fn sealed_row() -> Value {
        crate::crypto::aead::set_test_key();
        let job = serde_json::to_value(Reset {
            link: SECRET.into(),
        })
        .unwrap();
        store::<Reset>(job, aad).expect("sealed")
    }

    fn row(value: Value, aad: Aad) -> Stored {
        Stored::Row { value, aad }
    }

    fn fatal(got: Result<Reset, JobError>) -> bool {
        matches!(got, Err(JobError::Fatal(m)) if m == FORGED)
    }

    #[test]
    fn a_sealed_row_holds_no_plaintext_and_opens() {
        let stored = sealed_row();
        let text = stored.to_string();
        assert!(!text.contains("s3cr3t"), "{text}");
        assert_eq!(stored[MARKER], 1);
        let job: Reset = decode(row(stored, aad())).unwrap();
        assert_eq!(job.link, SECRET);
    }

    #[test]
    fn a_plain_job_is_stored_as_is() {
        let value = serde_json::json!({ "n": 3 });
        assert_eq!(
            store::<Open>(value.clone(), || unreachable!()).unwrap(),
            value
        );
    }

    #[test]
    fn tamper_or_another_kind_queue_or_tenant_is_fatal() {
        let stored = sealed_row();
        let mut tampered = stored.clone();
        let ct = tampered["ct"].as_str().unwrap().to_owned();
        let flipped = if ct.starts_with('A') { "B" } else { "A" };
        tampered["ct"] = Value::String(format!("{flipped}{}", &ct[1..]));
        assert!(fatal(decode(row(tampered, aad()))), "tamper");
        assert!(
            fatal(decode(row(serde_json::json!({ MARKER: 1 }), aad()))),
            "no ct"
        );
        for other in [
            Aad::new("test:other", Some("mail"), Some(7)),
            Aad::new(Reset::NAME, None, Some(7)),
            Aad::new(Reset::NAME, Some("bulk"), Some(7)),
            Aad::new(Reset::NAME, Some("mail"), Some(8)),
            Aad::new(Reset::NAME, Some("mail"), None),
        ] {
            assert!(fatal(decode(row(stored.clone(), other))));
        }
    }

    /// Length prefixes: moving a byte between fields changes the AAD.
    #[test]
    fn the_aad_frames_each_field() {
        assert_ne!(
            Aad::new("ab", None, None).0,
            Aad::new("a", Some("b"), None).0
        );
        assert_ne!(
            Aad::new("a", Some("1"), None).0,
            Aad::new("a", None, Some(1)).0
        );
    }

    /// A rolling deploy: an older release's plain row is never run here.
    #[test]
    fn a_plain_row_for_a_sealed_job_is_retried_not_run() {
        let plain = serde_json::to_value(Reset {
            link: SECRET.into(),
        })
        .unwrap();
        let Err(JobError::Retryable(msg)) = decode::<Reset>(row(plain, aad())) else {
            panic!("a plain row ran");
        };
        assert_eq!(msg, PLAIN_ROW);
        let newer = serde_json::json!({ MARKER: 2, "ct": "x" });
        let Err(JobError::Retryable(msg)) = decode::<Reset>(row(newer, aad())) else {
            panic!("a newer format ran");
        };
        assert_eq!(msg, NEWER_FORMAT);
    }

    /// The error text never quotes serde, which can quote the payload.
    #[test]
    fn a_sealed_decode_error_is_fixed_text() {
        crate::crypto::aead::set_test_key();
        let wrong = serde_json::json!({ "linkk": SECRET });
        let stored = seal(&wrong, &aad()).unwrap();
        let Err(JobError::Retryable(msg)) = decode::<Reset>(row(stored, aad())) else {
            panic!("decoded");
        };
        assert_eq!(msg, UNDECODABLE);
        let Err(JobError::Retryable(msg)) = decode::<Reset>(Stored::Memory(wrong)) else {
            panic!("decoded");
        };
        assert_eq!(msg, UNDECODABLE);
    }

    /// The in-memory queue keeps its own copy, never sealed.
    #[test]
    fn a_memory_payload_is_not_opened() {
        let plain = serde_json::to_value(Reset {
            link: SECRET.into(),
        })
        .unwrap();
        assert_eq!(decode::<Reset>(Stored::Memory(plain)).unwrap().link, SECRET);
    }

    #[test]
    fn a_short_key_is_refused_on_prod_only() {
        use crate::crypto::aead::KeyStatus;
        assert!(short_on_prod(KeyStatus::Short, "prod"));
        assert!(short_on_prod(KeyStatus::Short, "production"));
        assert!(!short_on_prod(KeyStatus::Short, "dev"));
        assert!(!short_on_prod(KeyStatus::Ok, "prod"));
    }

    /// `on_dead_letter` never sees a sealed job's payload, on any queue.
    #[tokio::test]
    async fn the_dead_letter_payload_is_redacted() {
        use crate::jobs::{InMemoryJobQueue, JobQueue as _, JobRegistry as _, JobSink as _};
        let q = InMemoryJobQueue::with_workers(1);
        q.register_with(|_: Reset, _ctx| async { Err(JobError::Fatal("no".into())) })
            .await;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = std::sync::Mutex::new(Some(tx));
        q.on_dead_letter(move |dl| {
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send(dl.payload);
            }
            async {}
        })
        .await;
        q.start().await;
        q.dispatch(&Reset {
            link: SECRET.into(),
        })
        .await
        .unwrap();
        let payload = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
            .await
            .expect("dead-lettered")
            .unwrap();
        q.shutdown().await;
        assert_eq!(payload, serde_json::json!({ "$rustango_sealed": 1 }));
    }

    #[cfg(feature = "jobs-postgres")]
    #[test]
    fn reseal_moves_a_previous_key_row_to_the_current_key() {
        let (old, new) = (Some("old-job-key"), Some("new-job-key"));
        let stored = sealed_under(old.unwrap(), &reset_bytes());
        let Resealed::Previous(fresh) = reseal_with(&stored, &aad(), new, old) else {
            panic!("not resealed");
        };
        assert!(matches!(
            reseal_with(&fresh, &aad(), new, None),
            Resealed::Current
        ));
        assert!(matches!(
            reseal_with(&stored, &aad(), new, None),
            Resealed::Unreadable
        ));
        assert!(matches!(
            reseal_with(&stored, &Aad::new("x", None, None), new, old),
            Resealed::Unreadable
        ));
        assert!(matches!(
            reseal_with(&serde_json::json!({ "n": 1 }), &aad(), new, old),
            Resealed::Plain
        ));
    }

    /// `plain` sealed under `key` as a database queue stores it.
    fn sealed_under(key: &str, plain: &[u8]) -> Value {
        let ct = crate::crypto::aead::encrypt_with(Some(key), plain, &aad().0).unwrap();
        wrap(&crate::crypto::aead::key_id(key), ct)
    }

    fn reset_bytes() -> Vec<u8> {
        serde_json::to_vec(&Reset {
            link: SECRET.into(),
        })
        .unwrap()
    }

    /// Mid-rotation a row sealed under the previous key still runs.
    #[test]
    fn a_previous_key_row_opens_before_reseal() {
        let stored = sealed_under("old-job-key", &reset_bytes());
        let opened = open_with(&stored, &aad(), Some("new-job-key"), Some("old-job-key"));
        assert_eq!(opened.unwrap()["link"], SECRET);
    }

    /// A worker without the row's key leaves it for one that has it.
    #[test]
    fn a_row_under_a_key_this_worker_lacks_waits() {
        let stored = sealed_under("k2-job-key", &reset_bytes());
        let Err(JobError::Retryable(msg)) = open_with(&stored, &aad(), Some("k1-job-key"), None)
        else {
            panic!("not left for another worker");
        };
        assert_eq!(msg, OTHER_KEY);
        let Err(JobError::Retryable(msg)) = open_with(&stored, &aad(), None, None) else {
            panic!("ran without a key");
        };
        assert_eq!(msg, NO_KEY);
    }

    /// A known key id over a ciphertext that key did not seal is forged.
    #[test]
    fn a_matching_key_id_that_fails_is_fatal() {
        let mut stored = sealed_under("k2-job-key", &reset_bytes());
        stored["kid"] = Value::String(crate::crypto::aead::key_id("k1-job-key"));
        let got = open_with(&stored, &aad(), Some("k1-job-key"), None);
        assert!(matches!(got, Err(JobError::Fatal(m)) if m == FORGED));
        let mut no_kid = sealed_under("k1-job-key", &reset_bytes());
        no_kid.as_object_mut().unwrap().remove("kid");
        let got = open_with(&no_kid, &aad(), Some("k1-job-key"), None);
        assert!(matches!(got, Err(JobError::Fatal(m)) if m == FORGED));
    }

    /// The envelope names the key without containing it.
    #[test]
    fn the_key_id_never_holds_the_key() {
        let stored = sealed_under("k1-job-key-secret", &reset_bytes());
        let text = stored.to_string();
        assert!(!text.contains("secret"), "{text}");
        assert_eq!(
            stored["kid"],
            crate::crypto::aead::key_id("k1-job-key-secret")
        );
    }
}
