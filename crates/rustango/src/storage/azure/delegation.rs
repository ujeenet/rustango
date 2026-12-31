//! The user delegation key a SAS is signed with when the storage signs
//! in with Entra ID. Cached, never logged.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};
use std::fmt;

use crate::storage::transport::xml_text;
use crate::storage::StorageError;

/// A key this close to its expiry is fetched again.
const REFRESH_MARGIN: i64 = 300;
/// A user delegation key may live at most 7 days; stay inside it.
const KEY_LIFETIME: i64 = 7 * 86_400 - 3_600;
/// The longest link a cached key must cover. A 7-day link outlives every key,
/// so without this each one fetched a new key; now it is one an hour.
const LONGEST_ASK: i64 = KEY_LIFETIME - 3_600;
const TS: &str = "%Y-%m-%dT%H:%M:%SZ";

/// A user delegation key: what a SAS is signed with and names.
#[derive(Clone)]
pub(super) struct DelegationKey {
    pub oid: String,
    pub tid: String,
    pub start: String,
    pub expiry: String,
    pub service: String,
    pub version: String,
    pub value: Vec<u8>,
    pub expires: DateTime<Utc>,
}

impl fmt::Debug for DelegationKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DelegationKey")
            .field("oid", &self.oid)
            .field("expiry", &self.expiry)
            .field("value", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl DelegationKey {
    /// Whether it is good until `until`, or as long as [`LONGEST_ASK`], and
    /// not about to expire.
    pub(super) fn covers(&self, until: DateTime<Utc>) -> bool {
        let now = Utc::now();
        self.expires >= until.min(now + Duration::seconds(LONGEST_ASK))
            && self.expires - Duration::seconds(REFRESH_MARGIN) > now
    }
}

/// The Get User Delegation Key body: valid from now for [`KEY_LIFETIME`].
pub(super) fn key_request() -> String {
    let now = Utc::now();
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><KeyInfo><Start>{}</Start><Expiry>{}</Expiry></KeyInfo>",
        now.format(TS),
        (now + Duration::seconds(KEY_LIFETIME)).format(TS)
    )
}

/// The `<Code>` of an error reply.
pub(super) fn error_code(xml: &str) -> String {
    xml_text(xml, "Code").unwrap_or_else(|| "unknown".to_owned())
}

pub(super) fn parse_key(xml: &str) -> Result<DelegationKey, StorageError> {
    let bad = |what: &str| StorageError::Io(format!("Azure delegation key reply: {what}"));
    let field = |name: &str| xml_text(xml, name).ok_or_else(|| bad(&format!("no {name}")));
    let expiry = field("SignedExpiry")?;
    let expires = DateTime::parse_from_rfc3339(&expiry)
        .map_err(|_| bad("bad SignedExpiry"))?
        .with_timezone(&Utc);
    let value = B64
        .decode(field("Value")?.trim())
        .map_err(|_| bad("Value is not base64"))?;
    Ok(DelegationKey {
        oid: field("SignedOid")?,
        tid: field("SignedTid")?,
        start: field("SignedStart")?,
        expiry,
        service: field("SignedService")?,
        version: field("SignedVersion")?,
        value,
        expires,
    })
}
