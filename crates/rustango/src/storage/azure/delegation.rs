//! The user delegation key a SAS is signed with when the storage signs
//! in with Entra ID. Cached, never logged.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};

use crate::storage::StorageError;

/// A key this close to its expiry is fetched again.
const REFRESH_MARGIN: i64 = 300;
/// A user delegation key may live at most 7 days; stay inside it.
const KEY_LIFETIME: i64 = 7 * 86_400 - 3_600;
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

impl std::fmt::Debug for DelegationKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DelegationKey")
            .field("oid", &self.oid)
            .field("expiry", &self.expiry)
            .field("value", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl DelegationKey {
    /// Whether it is good until `until` and not about to expire.
    pub(super) fn covers(&self, until: DateTime<Utc>) -> bool {
        self.expires >= until && self.expires - Duration::seconds(REFRESH_MARGIN) > Utc::now()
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

/// The text of `<tag>` in `xml`; the replies are flat.
fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let rest = &xml[xml.find(&format!("<{name}>"))? + name.len() + 2..];
    Some(&rest[..rest.find(&format!("</{name}>"))?])
}

pub(super) fn error_code(xml: &str) -> &str {
    tag(xml, "Code").unwrap_or("unknown")
}

pub(super) fn parse_key(xml: &str) -> Result<DelegationKey, StorageError> {
    let bad = |what: &str| StorageError::Io(format!("Azure delegation key reply: {what}"));
    let field = |name: &str| {
        tag(xml, name)
            .map(str::to_owned)
            .ok_or_else(|| bad(&format!("no {name}")))
    };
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
