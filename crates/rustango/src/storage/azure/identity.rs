//! Microsoft Entra ID credentials for [`AzureBlobStorage`](super::AzureBlobStorage):
//! the bearer token for Blob calls and the user delegation key for SAS.
//! Plain HTTP over `reqwest`; tokens and keys are cached, never logged.

use std::path::PathBuf;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};

use super::API_VERSION;
use crate::storage::encode_query;
use crate::storage::transport::{send_error, status_error, Http};
use crate::storage::StorageError;

const RESOURCE: &str = "https://storage.azure.com/";
const SCOPE: &str = "https://storage.azure.com/.default";
const IMDS_URL: &str = "http://169.254.169.254/metadata/identity/oauth2/token";
const DEFAULT_AUTHORITY: &str = "https://login.microsoftonline.com";
/// A token or key this close to its expiry is fetched again.
const REFRESH_MARGIN: i64 = 300;
/// A user delegation key may live at most 7 days; stay inside it.
const KEY_LIFETIME: i64 = 7 * 86_400 - 3_600;
const TS: &str = "%Y-%m-%dT%H:%M:%SZ";

/// Which Entra ID identity signs in. Build the storage with
/// [`AzureConfig::entra`](super::AzureConfig::entra).
#[derive(Clone)]
#[non_exhaustive]
pub enum AzureIdentity {
    /// A managed identity: App Service (`IDENTITY_ENDPOINT`) or the VM
    /// metadata service. `client_id` picks a user-assigned identity.
    ManagedIdentity { client_id: Option<String> },
    /// Workload identity: a federated token file, as on AKS.
    WorkloadIdentity {
        tenant_id: String,
        client_id: String,
        token_file: PathBuf,
    },
    /// An app registration's client secret.
    ClientSecret {
        tenant_id: String,
        client_id: String,
        client_secret: String,
    },
}

impl AzureIdentity {
    /// The system-assigned managed identity.
    #[must_use]
    pub fn managed_identity() -> Self {
        Self::ManagedIdentity { client_id: None }
    }

    /// Workload identity from `AZURE_TENANT_ID`, `AZURE_CLIENT_ID` and
    /// `AZURE_FEDERATED_TOKEN_FILE`, which AKS sets on the pod.
    ///
    /// # Errors
    /// [`StorageError::Io`] when one of them is missing.
    pub fn workload_identity_from_env() -> Result<Self, StorageError> {
        let var = |name: &str| {
            std::env::var(name).map_err(|_| StorageError::Io(format!("{name} is not set")))
        };
        Ok(Self::WorkloadIdentity {
            tenant_id: var("AZURE_TENANT_ID")?,
            client_id: var("AZURE_CLIENT_ID")?,
            token_file: var("AZURE_FEDERATED_TOKEN_FILE")?.into(),
        })
    }

    /// A tenant id goes into a URL path: refuse anything but a GUID or domain.
    pub(super) fn validate(&self) -> Result<(), StorageError> {
        let tenant = match self {
            Self::ManagedIdentity { .. } => return Ok(()),
            Self::WorkloadIdentity { tenant_id, .. } | Self::ClientSecret { tenant_id, .. } => {
                tenant_id
            }
        };
        let ok = !tenant.is_empty()
            && tenant
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
        if ok {
            Ok(())
        } else {
            Err(StorageError::Io("Azure tenant id is not valid".into()))
        }
    }
}

impl std::fmt::Debug for AzureIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ManagedIdentity { client_id } => f
                .debug_struct("ManagedIdentity")
                .field("client_id", client_id)
                .finish(),
            Self::WorkloadIdentity {
                tenant_id,
                client_id,
                token_file,
            } => f
                .debug_struct("WorkloadIdentity")
                .field("tenant_id", tenant_id)
                .field("client_id", client_id)
                .field("token_file", token_file)
                .finish(),
            Self::ClientSecret {
                tenant_id,
                client_id,
                ..
            } => f
                .debug_struct("ClientSecret")
                .field("tenant_id", tenant_id)
                .field("client_id", client_id)
                .field("client_secret", &"<redacted>")
                .finish(),
        }
    }
}

struct Token {
    value: String,
    expires: DateTime<Utc>,
}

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

/// The token and key caches of one storage, and where to fetch them.
pub(super) struct Entra {
    identity: AzureIdentity,
    /// Overrides the IMDS / App Service / login URL (tests, sovereign clouds).
    token_url: Option<String>,
    /// `(IDENTITY_ENDPOINT, IDENTITY_HEADER)` on App Service.
    app_service: Option<(String, String)>,
    authority: String,
    token: tokio::sync::Mutex<Option<Token>>,
    key: tokio::sync::Mutex<Option<DelegationKey>>,
}

impl std::fmt::Debug for Entra {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entra")
            .field("identity", &self.identity)
            .field("token_url", &self.token_url)
            .finish_non_exhaustive()
    }
}

impl Entra {
    pub(super) fn new(
        identity: AzureIdentity,
        token_url: Option<String>,
        app_service: Option<(String, String)>,
        authority: Option<String>,
    ) -> Self {
        Self {
            identity,
            token_url,
            app_service,
            authority: authority.unwrap_or_else(|| DEFAULT_AUTHORITY.to_owned()),
            token: tokio::sync::Mutex::new(None),
            key: tokio::sync::Mutex::new(None),
        }
    }

    /// The environment a deployment sets: App Service and AKS variables.
    pub(super) fn from_env(identity: AzureIdentity, token_url: Option<String>) -> Self {
        let app_service = std::env::var("IDENTITY_ENDPOINT")
            .ok()
            .zip(std::env::var("IDENTITY_HEADER").ok());
        Self::new(
            identity,
            token_url,
            app_service,
            std::env::var("AZURE_AUTHORITY_HOST")
                .ok()
                .map(|h| h.trim_end_matches('/').to_owned()),
        )
    }

    /// A bearer token, cached until shortly before it expires. `fresh`
    /// skips the cache, as after a 401.
    pub(super) async fn bearer(&self, http: &Http, fresh: bool) -> Result<String, StorageError> {
        let mut slot = self.token.lock().await;
        if !fresh {
            if let Some(t) = slot.as_ref() {
                if t.expires - Duration::seconds(REFRESH_MARGIN) > Utc::now() {
                    return Ok(t.value.clone());
                }
            }
        }
        let token = self.fetch_token(http).await?;
        let value = token.value.clone();
        *slot = Some(token);
        Ok(value)
    }

    async fn fetch_token(&self, http: &Http) -> Result<Token, StorageError> {
        let get = reqwest::Method::GET;
        let req = match &self.identity {
            AzureIdentity::ManagedIdentity { client_id } => {
                let cid = client_id
                    .as_deref()
                    .map(|c| format!("&client_id={}", encode_query(c)))
                    .unwrap_or_default();
                let res = encode_query(RESOURCE);
                if let Some((url, header)) = &self.app_service {
                    let url = self.token_url.as_deref().unwrap_or(url);
                    let url = format!("{url}?api-version=2019-08-01&resource={res}{cid}");
                    http.request(get, &url, 0)
                        .header("x-identity-header", header)
                } else {
                    let url = self.token_url.as_deref().unwrap_or(IMDS_URL);
                    let url = format!("{url}?api-version=2018-02-01&resource={res}{cid}");
                    http.request(get, &url, 0).header("metadata", "true")
                }
            }
            AzureIdentity::ClientSecret {
                tenant_id,
                client_id,
                client_secret,
            } => self.post_form(
                http,
                tenant_id,
                &[
                    ("grant_type", "client_credentials"),
                    ("client_id", client_id),
                    ("client_secret", client_secret),
                    ("scope", SCOPE),
                ],
            ),
            AzureIdentity::WorkloadIdentity {
                tenant_id,
                client_id,
                token_file,
            } => {
                // The file is rotated by the platform: read it every time.
                let assertion = std::fs::read_to_string(token_file)
                    .map_err(|e| StorageError::Io(format!("Azure federated token file: {e}")))?;
                self.post_form(
                    http,
                    tenant_id,
                    &[
                        ("grant_type", "client_credentials"),
                        ("client_id", client_id),
                        (
                            "client_assertion_type",
                            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
                        ),
                        ("client_assertion", assertion.trim()),
                        ("scope", SCOPE),
                    ],
                )
            }
        };
        let resp = req.send().await.map_err(|e| send_error(&e))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        if !status.is_success() {
            // Name the error code only; the body is not echoed.
            let code = json["error"].as_str().unwrap_or("unknown");
            return Err(status_error(
                status,
                format!("Azure token request -> {status}: {code}"),
            ));
        }
        let value = json["access_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| StorageError::Io("Azure token reply has no access_token".into()))?
            .to_owned();
        Ok(Token {
            value,
            expires: expiry_of(&json),
        })
    }

    fn post_form(
        &self,
        http: &Http,
        tenant: &str,
        form: &[(&str, &str)],
    ) -> reqwest::RequestBuilder {
        let url = self
            .token_url
            .clone()
            .unwrap_or_else(|| format!("{}/{tenant}/oauth2/v2.0/token", self.authority));
        let body: Vec<String> = form
            .iter()
            .map(|(k, v)| format!("{k}={}", encode_query(v)))
            .collect();
        http.request(reqwest::Method::POST, &url, 0)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body.join("&"))
    }

    /// A user delegation key good until `until`, cached. `base` is the
    /// blob service root, such as `https://acct.blob.core.windows.net`.
    pub(super) async fn delegation_key(
        &self,
        http: &Http,
        base: &str,
        until: DateTime<Utc>,
    ) -> Result<DelegationKey, StorageError> {
        let mut slot = self.key.lock().await;
        if let Some(k) = slot.as_ref() {
            if k.expires >= until && k.expires - Duration::seconds(REFRESH_MARGIN) > Utc::now() {
                return Ok(k.clone());
            }
        }
        let key = self.fetch_key(http, base).await?;
        *slot = Some(key.clone());
        Ok(key)
    }

    async fn fetch_key(&self, http: &Http, base: &str) -> Result<DelegationKey, StorageError> {
        let now = Utc::now();
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><KeyInfo><Start>{}</Start><Expiry>{}</Expiry></KeyInfo>",
            now.format(TS),
            (now + Duration::seconds(KEY_LIFETIME)).format(TS)
        );
        let url = format!("{base}/?restype=service&comp=userdelegationkey");
        let mut fresh = false;
        loop {
            let token = self.bearer(http, fresh).await?;
            let resp = http
                .request(reqwest::Method::POST, &url, body.len() as u64)
                .header("authorization", format!("Bearer {token}"))
                .header("x-ms-version", API_VERSION)
                .header("content-type", "application/xml")
                .body(body.clone())
                .send()
                .await
                .map_err(|e| send_error(&e))?;
            let status = resp.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && !fresh {
                fresh = true;
                continue;
            }
            let text = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(status_error(
                    status,
                    format!(
                        "Azure Get User Delegation Key -> {status}: {}",
                        error_code(&text)
                    ),
                ));
            }
            return parse_key(&text);
        }
    }
}

/// `expires_in` (seconds, a string or a number) or `expires_on` (epoch seconds).
fn expiry_of(json: &serde_json::Value) -> DateTime<Utc> {
    let num = |v: &serde_json::Value| v.as_i64().or_else(|| v.as_str()?.parse().ok());
    if let Some(secs) = num(&json["expires_in"]) {
        return Utc::now() + Duration::seconds(secs);
    }
    num(&json["expires_on"])
        .and_then(|e| DateTime::from_timestamp(e, 0))
        .unwrap_or_else(|| Utc::now() + Duration::seconds(REFRESH_MARGIN))
}

/// The text of `<tag>` in `xml`; the replies are flat.
fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let rest = &xml[xml.find(&format!("<{name}>"))? + name.len() + 2..];
    Some(&rest[..rest.find(&format!("</{name}>"))?])
}

fn error_code(xml: &str) -> &str {
    tag(xml, "Code").unwrap_or("unknown")
}

fn parse_key(xml: &str) -> Result<DelegationKey, StorageError> {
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
