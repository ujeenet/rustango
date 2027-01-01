//! [`Storage`] over Azure Blob Storage. Server calls are signed with
//! the account's Shared Key; presigned URLs are service SAS tokens.
//! With [`AzureConfig::entra`] it uses a Microsoft Entra ID identity
//! instead: bearer tokens for calls, user delegation SAS for URLs.
//!
//! Plain HTTP over `reqwest`, signed with `hmac` and `sha2`, like the S3
//! backend — no Azure SDK.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::storage::azure::{AzureBlobStorage, AzureConfig};
//! use std::sync::Arc;
//!
//! // https://myaccount.blob.core.windows.net unless `.endpoint(..)` is set
//! let key = std::env::var("AZURE_STORAGE_KEY").unwrap();
//! let blobs = AzureBlobStorage::new(AzureConfig::new("myaccount", key, "uploads"))?;
//! let storage: rustango::storage::BoxedStorage = Arc::new(blobs);
//! storage.save("avatars/alice.png", &png_bytes).await?;
//! ```
//!
//! ## Entra ID (no account key)
//!
//! ```no_run
//! use rustango::azure::AzureIdentity;
//! use rustango::storage::azure::AzureConfig;
//!
//! // Managed identity; also `workload_identity_from_env()` or `client_secret(..)`.
//! let _cfg = AzureConfig::entra("myaccount", AzureIdentity::managed_identity(), "uploads");
//! ```
//!
//! [`AzureConfig::with_credential`] takes an
//! [`AzureCredential`] you also use elsewhere, so both share its tokens.
//! The token and the user delegation key are cached until shortly before
//! they expire; a 401 fetches a fresh token and retries once (not for a
//! streamed body, which is spent). The identity needs
//! `Storage Blob Data Contributor` and the delegator role
//! (`Storage Blob Delegator`) on the account.
//!
//! For Azurite set `endpoint` to `http://127.0.0.1:10000/devstoreaccount1`.
//!
//! ## What it does
//!
//! - Put Blob (block blobs up to 5000 MiB), Get Blob, Delete Blob,
//!   Get Blob Properties and List Blobs, signed with Shared Key.
//! - Presigned GET and PUT URLs as service SAS. A create-only PUT is
//!   granted `c` (create) without `w` (write), so the URL cannot
//!   replace an existing blob.
//! - [`AzureBlobStorage::create_container`] for setup scripts and tests.
//! - Streamed `save_stream` and `load_stream`. Above 5000 MiB the body
//!   goes as staged blocks, committed by one Put Block List.
//!
//! ## What it does not do
//!
//! - Sign headers into a SAS: Azure has no way to. The type and size in
//!   [`PutConditions`] are not enforced by the URL, so confirm a direct
//!   upload with [`Storage::metadata`]. `media` gives no direct-upload
//!   ticket on an Azure disk; use `save_bytes`.

use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;
use std::time::Duration;
use tokio::sync::Mutex;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;

use super::transport::{
    body_error, canonical_header_value, http_date, meta_headers, quoted_etag, send_error,
    split_endpoint, status_error, stream_body, with_bytes, with_version, xml_blocks, xml_text,
    Http, Parts, Split, MAX_PRESIGN_SECS,
};
use super::{
    already_exists, check_declared_len, list_limit, validate_key, validate_prefix, ByteStream,
    ListPage, ListedObject, ObjectMeta, PutConditions, Storage, StorageError, ACTIVE_EXTENSIONS,
};
use super::{encode_key, encode_query};
use crate::azure::{AccessToken, AzureAuthError, AzureCredential, AzureIdentity};
use crate::crypto::internal::hmac_sha256;

mod delegation;
use delegation::DelegationKey;

/// The token scope for Blob calls.
const SCOPE: &str = "https://storage.azure.com/.default";
/// What a managed identity asks for, with the slash it always sent.
const RESOURCE: &str = "https://storage.azure.com/";

/// REST version sent on every request and signed into every SAS.
/// 2019-12-12 raised Put Blob to 5000 MiB; 2020-12-06 set the SAS
/// string-to-sign layout used below.
const API_VERSION: &str = "2021-08-06";

/// The most one Put Blob takes: 5000 MiB.
const MAX_PUT_BLOB: u64 = 5000 << 20;

/// The most one block takes: 4000 MiB.
const MAX_BLOCK: u64 = 4000 << 20;

/// Above one Put Blob, blocks of at least 64 MiB; a blob holds 50,000.
const BLOCKS: Split = Split {
    max_single: MAX_PUT_BLOB,
    min_part: 64 << 20,
    max_parts: 50_000,
};

/// A request body.
enum Payload<'a> {
    /// No body at all.
    None,
    Bytes(&'a [u8]),
    /// Exactly this many bytes, sent as they arrive.
    Stream(ByteStream, u64),
}

/// How to reach the container. Build it with [`AzureConfig::new`].
#[derive(Clone)]
#[non_exhaustive]
pub struct AzureConfig {
    /// Storage account name.
    pub account: String,
    /// The account key, base64, as the portal shows it.
    pub account_key: String,
    pub container: String,
    /// `None` means `https://<account>.blob.core.windows.net`. Set it for
    /// Azurite, a sovereign cloud or a custom domain; a path is kept.
    pub endpoint: Option<String>,
    /// An Entra ID identity; `account_key` is then unused.
    pub identity: Option<AzureIdentity>,
    /// Overrides the metadata (IMDS / App Service) or login URL.
    pub token_url: Option<String>,
    /// A credential shared with other Azure calls; in place of `identity`.
    pub credential: Option<AzureCredential>,
    /// A shared access signature (the query part, without `?`) that signs
    /// every call; in place of a key or identity. Set by [`Self::sas`].
    pub sas: Option<String>,
}

impl AzureConfig {
    /// The account's default endpoint; see [`Self::endpoint`].
    #[must_use]
    pub fn new(
        account: impl Into<String>,
        account_key: impl Into<String>,
        container: impl Into<String>,
    ) -> Self {
        Self {
            account: account.into(),
            account_key: account_key.into(),
            container: container.into(),
            endpoint: None,
            identity: None,
            token_url: None,
            credential: None,
            sas: None,
        }
    }

    /// An Entra ID identity instead of the account key.
    #[must_use]
    pub fn entra(
        account: impl Into<String>,
        identity: AzureIdentity,
        container: impl Into<String>,
    ) -> Self {
        Self {
            identity: Some(identity),
            ..Self::new(account, "", container)
        }
    }

    /// An [`AzureCredential`] instead of the account key. Its tokens are
    /// shared with every other user of the same credential.
    #[must_use]
    pub fn with_credential(
        account: impl Into<String>,
        credential: AzureCredential,
        container: impl Into<String>,
    ) -> Self {
        Self {
            credential: Some(credential),
            ..Self::new(account, "", container)
        }
    }

    /// Sign in with a SAS token for the account or container, such as
    /// `sv=…&sig=…`. `account_url` must be `https`, as the token travels
    /// in every URL. Such a storage makes no presigned URLs: they would
    /// hand out its own SAS.
    #[must_use]
    pub fn sas(
        account_url: impl Into<String>,
        token: impl Into<String>,
        container: impl Into<String>,
    ) -> Self {
        let url: String = account_url.into();
        let host = url.strip_prefix("https://").unwrap_or_default();
        let account = host.split(['.', ':', '/']).next().unwrap_or_default();
        Self {
            endpoint: Some(url.clone()),
            sas: Some(token.into().trim_start_matches('?').to_owned()),
            ..Self::new(account, "", container)
        }
    }

    /// The token URL: IMDS, `IDENTITY_ENDPOINT` or the login authority.
    #[must_use]
    pub fn token_url(mut self, url: impl Into<String>) -> Self {
        self.token_url = Some(url.into());
        self
    }

    /// Azurite, a sovereign cloud or a custom domain; a path is kept.
    #[must_use]
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }
}

impl fmt::Debug for AzureConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AzureConfig")
            .field("account", &self.account)
            .field("account_key", &"<redacted>")
            .field("container", &self.container)
            .field("endpoint", &self.endpoint)
            .field("identity", &self.identity)
            .field("token_url", &self.token_url)
            .field("credential", &self.credential)
            .field("sas", &self.sas.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Storage backed by an Azure Blob Storage container.
pub struct AzureBlobStorage {
    account: String,
    auth: Auth,
    container: String,
    /// `scheme://host[:port]`.
    origin: String,
    /// The endpoint's path, such as `/devstoreaccount1` on Azurite.
    prefix: String,
    http: Http,
    blocks: Split,
}

/// How requests and SAS URLs are signed.
enum Auth {
    /// The account key: Shared Key calls, service SAS.
    SharedKey(Vec<u8>),
    /// Bearer tokens for calls, a user delegation SAS from the cached key.
    Entra {
        credential: AzureCredential,
        key: Mutex<Option<DelegationKey>>,
    },
    /// A SAS token added to every call's query.
    Sas(String),
}

impl Auth {
    fn entra(credential: AzureCredential) -> Self {
        Self::Entra {
            credential,
            key: Mutex::new(None),
        }
    }
}

/// What signs one call.
enum Signer<'a> {
    Key(&'a [u8]),
    Sas(&'a str),
    Bearer {
        credential: &'a AzureCredential,
        token: AccessToken,
    },
}

/// What signs a SAS: the account key, or a user delegation key.
#[derive(Clone, Copy)]
enum SasKey<'a> {
    Account(&'a [u8]),
    Delegation(&'a DelegationKey),
}

impl SasKey<'_> {
    fn key(&self) -> &[u8] {
        match self {
            Self::Account(key) => key,
            Self::Delegation(dk) => &dk.value,
        }
    }
}

/// A sign-in failure as a storage error; a refusal keeps its status.
fn auth_error(e: AzureAuthError) -> StorageError {
    match e {
        AzureAuthError::Rejected { status, .. } => StorageError::Status {
            status,
            message: e.to_string(),
        },
        _ => StorageError::Io(e.to_string()),
    }
}

/// The default timeouts are those of [`S3Storage`](crate::storage::s3::S3Storage).
impl crate::http::reqwest::WithHttp for AzureBlobStorage {
    fn with_http(mut self, http: reqwest::Client) -> Self {
        self.http = Http::Custom(http);
        self
    }
}

impl AzureBlobStorage {
    /// # Errors
    /// [`StorageError::Io`] when the account or container is empty, the
    /// key is not base64, or a SAS has another sign-in or no `https` URL.
    pub fn new(cfg: AzureConfig) -> Result<Self, StorageError> {
        if cfg.account.is_empty() || cfg.container.is_empty() {
            return Err(StorageError::Io(
                "Azure storage needs an account and a container".into(),
            ));
        }
        let auth = match (cfg.sas, cfg.credential, cfg.identity) {
            (Some(_), cred, id) if cred.is_some() || id.is_some() => {
                return Err(StorageError::Io(
                    "Azure storage takes a SAS or an identity, not both".into(),
                ))
            }
            (Some(sas), ..) => {
                let https = cfg
                    .endpoint
                    .as_deref()
                    .is_some_and(|e| e.starts_with("https://"));
                if !https || sas.is_empty() {
                    return Err(StorageError::Io(
                        "an Azure SAS needs a token and an https account URL".into(),
                    ));
                }
                Auth::Sas(sas)
            }
            (None, cred, id) => Self::key_or_identity(cred, id, cfg.token_url, &cfg.account_key)?,
        };
        let endpoint = cfg
            .endpoint
            .unwrap_or_else(|| format!("https://{}.blob.core.windows.net", cfg.account));
        let (origin, prefix) = split_endpoint(&endpoint);
        Ok(Self {
            account: cfg.account,
            auth,
            container: cfg.container,
            origin,
            prefix,
            http: Http::defaults(),
            blocks: BLOCKS,
        })
    }

    /// The sign-in when there is no SAS.
    fn key_or_identity(
        credential: Option<AzureCredential>,
        identity: Option<AzureIdentity>,
        token_url: Option<String>,
        account_key: &str,
    ) -> Result<Auth, StorageError> {
        Ok(match (credential, identity) {
            (Some(_), Some(_)) => {
                return Err(StorageError::Io(
                    "Azure storage takes an identity or a credential, not both".into(),
                ))
            }
            (Some(_), None) if token_url.is_some() => {
                return Err(StorageError::Io(
                    "set the token URL on the Azure credential".into(),
                ))
            }
            (Some(credential), None) => Auth::entra(credential),
            (None, Some(identity)) => {
                let mut credential = AzureCredential::new(identity).map_err(auth_error)?;
                if let Some(url) = token_url {
                    credential = credential.token_url(url);
                }
                Auth::entra(credential)
            }
            (None, None) => {
                let key = B64.decode(account_key.trim()).map_err(|e| {
                    StorageError::Io(format!("Azure account key is not base64: {e}"))
                })?;
                Auth::SharedKey(key)
            }
        })
    }

    /// Create the container. `Ok(false)` when it already exists.
    ///
    /// # Errors
    /// [`StorageError::Io`] on any other answer.
    pub async fn create_container(&self) -> Result<bool, StorageError> {
        let path = format!("{}/{}", self.prefix, self.container);
        let resp = self
            .send(
                reqwest::Method::PUT,
                &path,
                &[("restype", "container")],
                Payload::Bytes(b""),
                &PutConditions::new(),
                &[],
            )
            .await?;
        match resp.status() {
            reqwest::StatusCode::CREATED => Ok(true),
            status => {
                let body = resp.text().await.unwrap_or_default();
                // Any other 409, such as `ContainerBeingDeleted`, leaves no container.
                if status == reqwest::StatusCode::CONFLICT
                    && delegation::error_code(&body) == "ContainerAlreadyExists"
                {
                    return Ok(false);
                }
                Err(status_error(
                    status,
                    format!(
                        "Azure create container {} -> {status}: {body}",
                        self.container
                    ),
                ))
            }
        }
    }

    fn path(&self, key: &str) -> String {
        format!("{}/{}/{}", self.prefix, self.container, encode_key(key))
    }

    /// What signs one call: the account key, or a bearer token.
    async fn signer(&self) -> Result<Signer<'_>, StorageError> {
        match &self.auth {
            Auth::SharedKey(key) => Ok(Signer::Key(key)),
            Auth::Sas(sas) => Ok(Signer::Sas(sas)),
            Auth::Entra { credential, .. } => Ok(Signer::Bearer {
                credential,
                token: credential
                    .token_for(SCOPE, RESOURCE)
                    .await
                    .map_err(auth_error)?,
            }),
        }
    }

    /// One request, Shared Key or bearer signed. An Entra ID 401 drops the
    /// token and retries once; a streamed body is spent, so not then.
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Payload<'_>,
        put: &PutConditions,
        extra: &[(&'static str, &str)],
    ) -> Result<reqwest::Response, StorageError> {
        let again = match &body {
            Payload::None => Some(Payload::None),
            Payload::Bytes(b) => Some(Payload::Bytes(b)),
            Payload::Stream(..) => None,
        };
        let signer = self.signer().await?;
        let resp = self
            .send_once(method.clone(), path, query, body, put, extra, &signer)
            .await?;
        let Signer::Bearer { credential, token } = &signer else {
            return Ok(resp);
        };
        if resp.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }
        credential.refused(SCOPE, token).await;
        let Some(body) = again else { return Ok(resp) };
        let signer = self.signer().await?;
        self.send_once(method, path, query, body, put, extra, &signer)
            .await
    }

    /// [`Self::send`] once, signed by `signer`. `put` gives the content type
    /// and `If-None-Match: *`; its length is the body's own.
    #[allow(clippy::too_many_arguments)]
    async fn send_once(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Payload<'_>,
        put: &PutConditions,
        extra: &[(&'static str, &str)],
        signer: &Signer<'_>,
    ) -> Result<reqwest::Response, StorageError> {
        let content_type = canonical_header_value(put.content_type.as_deref())?;
        let if_none_match = put.create_only.then_some("*");
        let len = match &body {
            Payload::None => 0,
            Payload::Bytes(b) => b.len() as u64,
            Payload::Stream(_, len) => *len,
        };
        let now = u64::try_from(Utc::now().timestamp()).unwrap_or(0);
        let date = crate::text::http_date::http_date(now);
        let mut ms: Vec<(&str, String)> = vec![
            ("x-ms-date", date),
            ("x-ms-version", API_VERSION.to_owned()),
        ];
        ms.extend(extra.iter().map(|(k, v)| (*k, (*v).to_owned())));
        ms.sort_by(|a, b| a.0.cmp(b.0));

        let mut query = query.to_vec();
        query.sort_unstable();
        let mut resource = format!("/{}{path}", self.account);
        for (k, v) in &query {
            let _ = write!(resource, "\n{k}:{v}");
        }
        let auth = match signer {
            Signer::Bearer { token, .. } => Some(format!("Bearer {}", token.secret())),
            Signer::Sas(_) => None,
            Signer::Key(key) => {
                let string_to_sign = shared_key_string(
                    method.as_str(),
                    len,
                    content_type.as_deref(),
                    if_none_match,
                    &ms,
                    &resource,
                );
                let sig = B64.encode(hmac_sha256(key, string_to_sign.as_bytes()));
                Some(format!("SharedKey {}:{sig}", self.account))
            }
        };

        let mut q: Vec<String> = query
            .iter()
            .map(|(k, v)| format!("{}={}", encode_query(k), encode_query(v)))
            .collect();
        if let Signer::Sas(sas) = signer {
            q.push((*sas).to_owned());
        }
        let mut url = format!("{}{path}", self.origin);
        if !q.is_empty() {
            url = format!("{url}?{}", q.join("&"));
        }
        let mut req = self.http.request(method.clone(), &url, len);
        if let Some(auth) = auth {
            req = req.header("authorization", auth);
        }
        for (k, v) in &ms {
            req = req.header(*k, v);
        }
        if let Some(ct) = content_type {
            req = req.header("content-type", ct);
        }
        if let Some(v) = if_none_match {
            req = req.header("if-none-match", v);
        }
        match body {
            Payload::None => {}
            Payload::Bytes(b) => req = with_bytes(req, &method, b),
            Payload::Stream(body, len) => {
                req = req
                    .header("content-length", len)
                    .body(stream_body(body, len));
            }
        }
        req.send().await.map_err(send_error)
    }

    /// A SAS URL for one blob with `permissions`; with an Entra ID
    /// identity a user delegation SAS. `ttl` is capped at seven days.
    async fn sas_url(
        &self,
        key: &str,
        permissions: &str,
        ttl: Duration,
        overrides: Option<(&str, &str)>,
    ) -> Result<String, StorageError> {
        validate_key(key)?;
        let secs = ttl.as_secs().clamp(1, MAX_PRESIGN_SECS);
        let secs = i64::try_from(secs).unwrap_or(i64::MAX);
        let until = Utc::now() + chrono::Duration::seconds(secs);
        let fmt = |t: DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        match &self.auth {
            Auth::SharedKey(account_key) => Ok(self.sas_url_with(
                key,
                permissions,
                &fmt(until),
                overrides,
                SasKey::Account(account_key),
            )),
            Auth::Sas(_) => Err(StorageError::Io(
                "a storage signed in with a SAS makes no presigned URLs: they would hand out its own SAS"
                    .into(),
            )),
            Auth::Entra { key: cached, .. } => {
                let dk = self.delegation_key(cached, until).await?;
                let expiry = fmt(until.min(dk.expires));
                Ok(self.sas_url_with(
                    key,
                    permissions,
                    &expiry,
                    overrides,
                    SasKey::Delegation(&dk),
                ))
            }
        }
    }

    /// A user delegation key good until `until`, from `cached` or fetched.
    async fn delegation_key(
        &self,
        cached: &Mutex<Option<DelegationKey>>,
        until: DateTime<Utc>,
    ) -> Result<DelegationKey, StorageError> {
        let mut slot = cached.lock().await;
        if let Some(k) = slot.as_ref().filter(|k| k.covers(until)) {
            return Ok(k.clone());
        }
        let body = delegation::key_request();
        let resp = self
            .send(
                reqwest::Method::POST,
                &format!("{}/", self.prefix),
                &[("restype", "service"), ("comp", "userdelegationkey")],
                Payload::Bytes(body.as_bytes()),
                &PutConditions::new().content_type("application/xml"),
                &[],
            )
            .await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(status_error(
                status,
                format!(
                    "Azure Get User Delegation Key -> {status}: {}",
                    delegation::error_code(&text)
                ),
            ));
        }
        let key = delegation::parse_key(&text)?;
        *slot = Some(key.clone());
        Ok(key)
    }

    /// [`Self::sas_url`] expiring at `expiry` (`%Y-%m-%dT%H:%M:%SZ`).
    #[cfg(test)]
    fn sas_url_until(&self, key: &str, permissions: &str, expiry: &str) -> String {
        let Auth::SharedKey(account_key) = &self.auth else {
            panic!("an account key signs this SAS");
        };
        self.sas_url_with(key, permissions, expiry, None, SasKey::Account(account_key))
    }

    /// `string_to_sign` signed with the account key.
    #[cfg(test)]
    fn sign(&self, string_to_sign: &str) -> String {
        let Auth::SharedKey(account_key) = &self.auth else {
            panic!("no account key");
        };
        B64.encode(hmac_sha256(account_key, string_to_sign.as_bytes()))
    }

    /// [`Self::sas_url_until`] with optional `(rscd, rsct)` response overrides,
    /// signed by `signer`.
    fn sas_url_with(
        &self,
        key: &str,
        permissions: &str,
        expiry: &str,
        overrides: Option<(&str, &str)>,
        signer: SasKey<'_>,
    ) -> String {
        // Refuse plain http when the endpoint is https.
        let protocol = if self.origin.starts_with("https://") {
            "https"
        } else {
            ""
        };
        let resource = format!("/blob/{}/{}/{key}", self.account, self.container);
        let (sig, dk) = match signer {
            SasKey::Delegation(dk) => (
                delegation_sas_string(permissions, expiry, &resource, protocol, overrides, dk),
                Some(dk),
            ),
            SasKey::Account(_) => (
                sas_string_with(permissions, expiry, &resource, protocol, overrides),
                None,
            ),
        };
        let sig = B64.encode(hmac_sha256(signer.key(), sig.as_bytes()));
        let mut query = vec![
            ("sv", API_VERSION),
            ("sr", "b"),
            ("sp", permissions),
            ("se", expiry),
        ];
        if let Some(dk) = dk {
            query.extend([
                ("skoid", dk.oid.as_str()),
                ("sktid", dk.tid.as_str()),
                ("skt", dk.start.as_str()),
                ("ske", dk.expiry.as_str()),
                ("sks", dk.service.as_str()),
                ("skv", dk.version.as_str()),
            ]);
        }
        if !protocol.is_empty() {
            query.push(("spr", protocol));
        }
        if let Some((rscd, rsct)) = overrides {
            query.push(("rscd", rscd));
            query.push(("rsct", rsct));
        }
        query.push(("sig", sig.as_str()));
        let query: Vec<String> = query
            .iter()
            .map(|(k, v)| format!("{k}={}", encode_query(v)))
            .collect();
        format!("{}{}?{}", self.origin, self.path(key), query.join("&"))
    }

    /// Put Block for each part, then Put Block List. Uncommitted blocks
    /// are never visible and Azure discards them, so a failure stores nothing.
    async fn put_blocks(
        &self,
        key: &str,
        len: u64,
        body: ByteStream,
        put: &PutConditions,
    ) -> Result<(), StorageError> {
        if len > MAX_BLOCK.saturating_mul(self.blocks.max_parts) {
            return Err(StorageError::Io(format!(
                "Azure PUT {key}: {len} bytes is over what a block blob holds"
            )));
        }
        // Fail fast on a blob that is surely there; the list still decides.
        if put.create_only && matches!(self.exists(key).await, Ok(true)) {
            return Err(already_exists(key));
        }
        self.commit_blocks(key, len, body, put).await
    }

    /// [`Self::put_blocks`] past its checks.
    async fn commit_blocks(
        &self,
        key: &str,
        len: u64,
        body: ByteStream,
        put: &PutConditions,
    ) -> Result<(), StorageError> {
        let path = self.path(key);
        let block = self.blocks.part_size(len);
        // A fresh prefix, so a concurrent upload to the key never commits ours.
        let upload = uuid::Uuid::new_v4().simple().to_string();
        let mut parts = Parts::new(body, len);
        let mut ids = Vec::new();
        let mut sent = 0;
        while sent < len {
            let size = block.min(len - sent);
            // The same length for every id, as Azure wants.
            let id = B64.encode(format!("{upload}-{:05}", ids.len()));
            let (stream, back) = parts.take(size);
            let resp = self
                .send(
                    reqwest::Method::PUT,
                    &path,
                    &[("comp", "block"), ("blockid", &id)],
                    Payload::Stream(stream, size),
                    &PutConditions::new(),
                    &[],
                )
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(status_error(
                    status,
                    format!("Azure Put Block {key} -> {status}: {text}"),
                ));
            }
            parts = back.await.map_err(|_| {
                StorageError::Io(format!("Azure Put Block {key}: block not fully sent"))
            })?;
            ids.push(id);
            sent += size;
        }
        parts.finish().await?;

        let mut xml = String::from(r#"<?xml version="1.0" encoding="utf-8"?><BlockList>"#);
        for id in &ids {
            let _ = write!(xml, "<Latest>{id}</Latest>");
        }
        xml.push_str("</BlockList>");
        let content_type = canonical_header_value(put.content_type.as_deref())?;
        let mut extra = Vec::new();
        if let Some(ct) = content_type.as_deref() {
            extra.push(("x-ms-blob-content-type", ct));
        }
        let cond = PutConditions {
            create_only: put.create_only,
            ..PutConditions::default()
        };
        let resp = self
            .send(
                reqwest::Method::PUT,
                &path,
                &[("comp", "blocklist")],
                Payload::Bytes(xml.as_bytes()),
                &cond,
                &extra,
            )
            .await?;
        check_put(resp, key, put.create_only, "Put Block List").await
    }

    /// Get Blob, its status checked.
    async fn get(&self, key: &str) -> Result<reqwest::Response, StorageError> {
        let resp = self.blob(reqwest::Method::GET, key).await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(StorageError::NotFound(key.to_owned()));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(status_error(
                status,
                format!("Azure GET {key} -> {status}: {body}"),
            ));
        }
        Ok(resp)
    }

    async fn blob(
        &self,
        method: reqwest::Method,
        key: &str,
    ) -> Result<reqwest::Response, StorageError> {
        validate_key(key)?;
        self.send(
            method,
            &self.path(key),
            &[],
            Payload::None,
            &PutConditions::new(),
            &[],
        )
        .await
    }
}

/// A write's answer. Under `create_only`, 412 or 409 `BlobAlreadyExists`
/// means the blob is there; a lease or immutability 409 stays an error.
async fn check_put(
    resp: reqwest::Response,
    key: &str,
    create_only: bool,
    what: &str,
) -> Result<(), StorageError> {
    let status = resp.status();
    let code = resp
        .headers()
        .get("x-ms-error-code")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let taken = status == reqwest::StatusCode::PRECONDITION_FAILED
        || (status == reqwest::StatusCode::CONFLICT && code == "BlobAlreadyExists");
    if create_only && taken {
        return Err(already_exists(key));
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(status_error(
            status,
            format!("Azure {what} {key} -> {status}: {body}"),
        ));
    }
    Ok(())
}

/// The Shared Key string-to-sign for the Blob service. Content-Length
/// is empty for an empty body (versions 2015-02-21 and later).
fn shared_key_string(
    method: &str,
    len: u64,
    content_type: Option<&str>,
    if_none_match: Option<&str>,
    ms_headers: &[(&str, String)],
    resource: &str,
) -> String {
    let len = if len == 0 {
        String::new()
    } else {
        len.to_string()
    };
    let ct = content_type.unwrap_or("");
    let inm = if_none_match.unwrap_or("");
    let headers = ms_headers.iter().fold(String::new(), |mut out, (k, v)| {
        let _ = writeln!(out, "{k}:{v}");
        out
    });
    // VERB, Content-Encoding, -Language, -Length, -MD5, -Type, Date,
    // If-Modified-Since, If-Match, If-None-Match, If-Unmodified-Since, Range.
    format!("{method}\n\n\n{len}\n\n{ct}\n\n\n\n{inm}\n\n\n{headers}{resource}")
}

/// [`sas_string_with`] without response overrides.
#[cfg(test)]
fn sas_string(permissions: &str, expiry: &str, resource: &str, protocol: &str) -> String {
    sas_string_with(permissions, expiry, resource, protocol, None)
}

/// The service SAS string-to-sign (versions 2020-12-06 and later) with
/// no start, identifier, IP, snapshot or scope; `overrides` sets `(rscd, rsct)`.
fn sas_string_with(
    permissions: &str,
    expiry: &str,
    resource: &str,
    protocol: &str,
    overrides: Option<(&str, &str)>,
) -> String {
    let (rscd, rsct) = overrides.unwrap_or(("", ""));
    [
        permissions,
        "",
        expiry,
        resource,
        "",
        "",
        protocol,
        API_VERSION,
        "b",
        "",
        "",
        "",
        rscd,
        "",
        "",
        rsct,
    ]
    .join("\n")
}

/// The user delegation SAS string-to-sign (2020-12-06 and later): the
/// service layout with the key's fields after the resource, and no
/// authorized user, correlation id, IP, snapshot or scope.
fn delegation_sas_string(
    permissions: &str,
    expiry: &str,
    resource: &str,
    protocol: &str,
    overrides: Option<(&str, &str)>,
    dk: &DelegationKey,
) -> String {
    let (rscd, rsct) = overrides.unwrap_or(("", ""));
    [
        permissions,
        "",
        expiry,
        resource,
        &dk.oid,
        &dk.tid,
        &dk.start,
        &dk.expiry,
        &dk.service,
        &dk.version,
        "",
        "",
        "",
        "",
        protocol,
        API_VERSION,
        "b",
        "",
        "",
        "",
        rscd,
        "",
        "",
        rsct,
    ]
    .join("\n")
}

/// `(rscd, rsct)` for a blob a browser would run or load as code when
/// opened from the storage origin: served as an untyped download.
fn download_override(key: &str) -> Option<(&'static str, &'static str)> {
    let ext = key.rsplit_once('.')?.1.to_ascii_lowercase();
    (ACTIVE_EXTENSIONS.contains(&ext.as_str()) || matches!(ext.as_str(), "css" | "wasm"))
        .then_some(("attachment", "application/octet-stream"))
}

#[async_trait]
impl Storage for AzureBlobStorage {
    async fn save(&self, key: &str, data: &[u8]) -> Result<(), StorageError> {
        self.save_with_content_type(key, data, None).await
    }

    async fn save_with_content_type(
        &self,
        key: &str,
        data: &[u8],
        content_type: Option<&str>,
    ) -> Result<(), StorageError> {
        validate_key(key)?;
        let put = PutConditions {
            content_type: content_type.map(str::to_owned),
            ..PutConditions::default()
        };
        let resp = self
            .send(
                reqwest::Method::PUT,
                &self.path(key),
                &[],
                Payload::Bytes(data),
                &put,
                &[("x-ms-blob-type", "BlockBlob")],
            )
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(status_error(
                status,
                format!("Azure PUT {key} -> {status}: {body}"),
            ));
        }
        Ok(())
    }

    /// One Put Blob up to 5000 MiB, staged blocks above.
    async fn save_stream(
        &self,
        key: &str,
        len: u64,
        body: ByteStream,
        put: &PutConditions,
    ) -> Result<(), StorageError> {
        validate_key(key)?;
        check_declared_len(key, len, put)?;
        if len > self.blocks.max_single {
            return self.put_blocks(key, len, body, put).await;
        }
        let resp = self
            .send(
                reqwest::Method::PUT,
                &self.path(key),
                &[],
                Payload::Stream(body, len),
                put,
                &[("x-ms-blob-type", "BlockBlob")],
            )
            .await?;
        check_put(resp, key, put.create_only, "PUT").await
    }

    async fn load(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        let bytes = self.get(key).await?.bytes().await.map_err(body_error)?;
        // Reuses the buffer when the body is uniquely owned.
        Ok(Vec::from(bytes))
    }

    async fn load_stream(&self, key: &str) -> Result<ByteStream, StorageError> {
        Ok(ByteStream::from_response(self.get(key).await?))
    }

    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        let resp = self.blob(reqwest::Method::DELETE, key).await?;
        let status = resp.status();
        // 202 on success; a missing blob is already gone.
        if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        let body = resp.text().await.unwrap_or_default();
        Err(status_error(
            status,
            format!("Azure DELETE {key} -> {status}: {body}"),
        ))
    }

    async fn exists(&self, key: &str) -> Result<bool, StorageError> {
        Ok(self.metadata(key).await?.is_some())
    }

    fn url(&self, key: &str) -> Option<String> {
        Some(format!("{}{}", self.origin, self.path(key)))
    }

    async fn presigned_get_url(&self, key: &str, ttl: Duration) -> Option<String> {
        self.sas_url(key, "r", ttl, download_override(key))
            .await
            .ok()
    }

    async fn presigned_put_url(
        &self,
        key: &str,
        ttl: Duration,
        put: &PutConditions,
    ) -> Option<String> {
        let permissions = if put.create_only { "c" } else { "cw" };
        self.sas_url(key, permissions, ttl, None).await.ok()
    }

    /// A SAS cannot sign headers, so the size and type are not held.
    fn presigned_put_enforces_conditions(&self) -> bool {
        false
    }

    fn presigned_put_headers(&self, put: &PutConditions) -> BTreeMap<String, String> {
        let mut headers = put.headers();
        headers.insert("x-ms-blob-type".to_owned(), "BlockBlob".to_owned());
        headers
    }

    async fn metadata(&self, key: &str) -> Result<Option<ObjectMeta>, StorageError> {
        let resp = self.blob(reqwest::Method::HEAD, key).await?;
        let status = resp.status();
        // Only a 404 means absent; a 403 or 503 must not read as "gone".
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(status_error(
                status,
                format!("Azure HEAD {key} -> {status}"),
            ));
        }
        let header = |name| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let size = header(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .ok_or_else(|| StorageError::Io(format!("Azure HEAD {key}: no Content-Length")))?;
        let meta = ObjectMeta::new(size, header(reqwest::header::CONTENT_TYPE))
            .metadata(meta_headers(resp.headers(), "x-ms-meta-"));
        Ok(Some(with_version(meta, resp.headers())))
    }

    /// List Blobs with their metadata; `next` is Azure's marker.
    async fn list(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<ListPage, StorageError> {
        validate_prefix(prefix)?;
        let max = list_limit(limit).to_string();
        let mut query = vec![
            ("restype", "container"),
            ("comp", "list"),
            ("include", "metadata"),
            ("prefix", prefix),
            ("maxresults", max.as_str()),
        ];
        if let Some(marker) = after {
            query.push(("marker", marker));
        }
        let path = format!("{}/{}", self.prefix, self.container);
        let resp = self
            .send(
                reqwest::Method::GET,
                &path,
                &query,
                Payload::None,
                &PutConditions::new(),
                &[],
            )
            .await?;
        let status = resp.status();
        let text = resp.text().await.map_err(body_error)?;
        if !status.is_success() {
            return Err(status_error(
                status,
                format!(
                    "Azure List Blobs {prefix:?} -> {status}: {}",
                    delegation::error_code(&text)
                ),
            ));
        }
        // Metadata keys are element names: only the list itself counts.
        let blobs = xml_blocks(&text, "Blobs");
        let objects = blobs
            .first()
            .map(|b| xml_blocks(b, "Blob"))
            .unwrap_or_default()
            .into_iter()
            .map(|item| listed_blob(item, prefix))
            .collect::<Result<_, _>>()?;
        let tail = text.rfind("</Blobs>").map_or(text.as_str(), |i| &text[i..]);
        let next = xml_text(tail, "NextMarker").filter(|m| !m.is_empty());
        Ok(ListPage::new(objects, next))
    }
}

/// One `<Blob>` of a List Blobs answer. Each field is read from its own
/// part, so a metadata key cannot stand in for it.
fn listed_blob(item: &str, prefix: &str) -> Result<ListedObject, StorageError> {
    let bad = || {
        StorageError::Io(format!(
            "Azure List Blobs {prefix:?}: an entry has no Name or size"
        ))
    };
    let head = item.split("<Properties>").next().unwrap_or(item);
    let key = blob_name(head).ok_or_else(bad)?;
    let props = xml_blocks(item, "Properties");
    let props = props.first().copied().unwrap_or_default();
    let size = xml_text(props, "Content-Length")
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(bad)?;
    let mut meta = ObjectMeta::new(
        size,
        xml_text(props, "Content-Type").filter(|t| !t.is_empty()),
    );
    meta.etag = xml_text(props, "Etag").map(|e| quoted_etag(&e));
    meta.last_modified = xml_text(props, "Last-Modified").and_then(|t| http_date(&t));
    if let Some(block) = xml_blocks(item, "Metadata").first() {
        meta.metadata = xml_children(block);
    }
    Ok(ListedObject::new(key, meta))
}

/// The blob's name; `Encoded="true"` marks one Azure percent-encoded
/// because it holds characters XML cannot carry.
fn blob_name(head: &str) -> Option<String> {
    if let Some(name) = xml_text(head, "Name") {
        return Some(name);
    }
    let raw = xml_text(&head.replace("<Name Encoded=\"true\">", "<Name>"), "Name")?;
    let name = crate::http::url_codec::percent_decode_path(&raw);
    // Bytes that are not UTF-8 would come back as U+FFFD: no key to trust.
    (!name.contains('\u{FFFD}') || raw.contains('\u{FFFD}')).then_some(name)
}

/// `<name>value</name>` pairs of a flat XML block, names lowercased.
fn xml_children(block: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut rest = block;
    while let Some(i) = rest.find('<') {
        let Some(j) = rest[i..].find('>') else { break };
        let name = &rest[i + 1..i + j];
        rest = &rest[i + j + 1..];
        if name.ends_with('/') || name.starts_with('/') {
            continue;
        }
        let close = format!("</{name}>");
        let Some(k) = rest.find(&close) else { break };
        if let Some(value) = xml_text(&format!("<{name}>{}{close}", &rest[..k]), name) {
            out.insert(name.to_ascii_lowercase(), value);
        }
        rest = &rest[k + close.len()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::transport::testing::{
        self, paced_body, serve, serve_counted, serve_many, Reply, Served,
    };
    use super::*;
    use crate::http::url_codec;
    use std::env;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tokio::net::TcpListener;

    /// Azurite's well-known development key.
    const DEV_KEY: &str =
        "Eby8vdM02xNOcqFlqUwJPLlmEtlCDXJ1OUzFT50uSRZ6IFsuFq2UVErCz4I6tq/K1SZFPTOtr/KBHBeksoGMGw==";

    fn cfg() -> AzureConfig {
        AzureConfig {
            account: "acct".into(),
            account_key: DEV_KEY.into(),
            container: "media".into(),
            endpoint: None,
            identity: None,
            token_url: None,
            credential: None,
            sas: None,
        }
    }

    fn query(url: &str, name: &str) -> Option<String> {
        url.split_once('?')?
            .1
            .split('&')
            .find_map(|p| p.strip_prefix(&format!("{name}=")))
            .map(url_codec::percent_decode_path)
    }

    #[test]
    fn default_endpoint_is_the_account_blob_host() {
        let s = AzureBlobStorage::new(cfg()).unwrap();
        assert_eq!(
            s.url("a/b c.png").as_deref(),
            Some("https://acct.blob.core.windows.net/media/a/b%20c.png")
        );
    }

    #[test]
    fn azurite_endpoint_keeps_its_account_path() {
        let s = AzureBlobStorage::new(AzureConfig {
            endpoint: Some("http://127.0.0.1:10000/devstoreaccount1/".into()),
            ..cfg()
        })
        .unwrap();
        assert_eq!(
            s.url("k").as_deref(),
            Some("http://127.0.0.1:10000/devstoreaccount1/media/k")
        );
    }

    #[test]
    fn a_key_that_is_not_base64_is_refused() {
        let err = AzureBlobStorage::new(AzureConfig {
            account_key: "not base64!".into(),
            ..cfg()
        })
        .err()
        .unwrap();
        assert!(err.to_string().contains("base64"), "{err}");
    }

    #[test]
    fn config_debug_hides_the_key() {
        assert!(!format!("{:?}", cfg()).contains(DEV_KEY));
    }

    #[test]
    fn shared_key_string_has_twelve_standard_lines() {
        let s = shared_key_string(
            "PUT",
            3,
            Some("text/plain"),
            None,
            &[
                ("x-ms-date", "D".into()),
                ("x-ms-version", API_VERSION.into()),
            ],
            "/acct/media/k",
        );
        assert_eq!(
            s,
            format!(
                "PUT\n\n\n3\n\ntext/plain\n\n\n\n\n\n\nx-ms-date:D\nx-ms-version:{API_VERSION}\n/acct/media/k"
            )
        );
        // An empty body signs an empty Content-Length.
        assert!(shared_key_string("GET", 0, None, None, &[], "/r").starts_with("GET\n\n\n\n"));
    }

    // Known answers. The strings follow Microsoft's documented
    // layouts; the signatures were computed apart from this code (Python hmac).

    #[test]
    fn shared_key_matches_a_known_answer() {
        let date = "Fri, 26 Jun 2015 23:39:12 GMT";
        let sts = "GET\n\n\n\n\n\n\n\n\n\n\n\nx-ms-date:Fri, 26 Jun 2015 23:39:12 GMT\n\
                   x-ms-version:2021-08-06\n/acct/media/a%20b.txt";
        let ms = [
            ("x-ms-date", date.to_owned()),
            ("x-ms-version", API_VERSION.to_owned()),
        ];
        let built = shared_key_string("GET", 0, None, None, &ms, "/acct/media/a%20b.txt");
        assert_eq!(built, sts);
        let s = AzureBlobStorage::new(cfg()).unwrap();
        assert_eq!(s.sign(sts), "5RsQE6wn+6G2f4efZ9R7ckXr5AoqTeph5BS8GkEBBnI=");
    }

    #[test]
    fn service_sas_matches_a_known_answer() {
        let se = "2026-01-02T03:04:05Z";
        assert_eq!(
            sas_string("r", se, "/blob/acct/media/dir/a b.csv", "https"),
            "r\n\n2026-01-02T03:04:05Z\n/blob/acct/media/dir/a b.csv\n\n\nhttps\n2021-08-06\nb\n\n\n\n\n\n\n"
        );
        let s = AzureBlobStorage::new(cfg()).unwrap();
        assert_eq!(
            s.sas_url_until("dir/a b.csv", "r", se),
            "https://acct.blob.core.windows.net/media/dir/a%20b.csv?sv=2021-08-06&sr=b&sp=r\
             &se=2026-01-02T03%3A04%3A05Z&spr=https&sig=wjB5n7%2FJ0gN22ZlUCg2NcaXwJITF3yiDnxLRMAb6lsY%3D"
        );
        let azurite = AzureBlobStorage::new(
            AzureConfig::new("devstoreaccount1", DEV_KEY, "media")
                .endpoint("http://127.0.0.1:10000/devstoreaccount1"),
        )
        .unwrap();
        assert_eq!(
            azurite.sas_url_until("k", "c", se),
            "http://127.0.0.1:10000/devstoreaccount1/media/k?sv=2021-08-06&sr=b&sp=c\
             &se=2026-01-02T03%3A04%3A05Z&sig=fLbuL%2BiUNswC%2Bjzrqbn%2BgSf0V2sD7P8iaSX6vSdyJCY%3D"
        );
    }

    /// A query parameter joins the canonicalized resource as `\nname:value`.
    #[tokio::test]
    async fn create_container_signs_the_documented_layout() {
        let (ep, req) = mock(201).await;
        assert!(mock_storage(ep).create_container().await.unwrap());
        let head = req.await.unwrap();
        assert!(
            head.starts_with("PUT /acct/media?restype=container "),
            "{head}"
        );
        let sts = format!(
            "PUT\n\n\n\n\n\n\n\n\n\n\n\nx-ms-date:{}\nx-ms-version:2021-08-06\n\
             /acct/acct/media\nrestype:container",
            header(&head, "x-ms-date")
        );
        let key = B64.decode(DEV_KEY).unwrap();
        let sig = B64.encode(hmac_sha256(&key, sts.as_bytes()));
        assert_eq!(
            header(&head, "authorization"),
            format!("SharedKey acct:{sig}")
        );
    }

    /// Only "it is there" is a no; a container still being deleted is an error.
    #[tokio::test]
    async fn a_container_being_deleted_does_not_exist_already() {
        let create = |code: &'static str| async move {
            let body = format!("<?xml version=\"1.0\"?><Error><Code>{code}</Code></Error>");
            let (ep, _req) = serve(409, String::new(), body.into_bytes()).await;
            mock_storage(ep).create_container().await
        };
        assert!(!create("ContainerAlreadyExists").await.unwrap());
        let err = create("ContainerBeingDeleted").await.unwrap_err();
        assert!(err.to_string().contains("ContainerBeingDeleted"), "{err}");
    }

    /// Azure refuses a PUT without the header.
    #[tokio::test]
    async fn an_empty_file_says_it_is_empty() {
        let (ep, req) = mock(201).await;
        mock_storage(ep).save("empty.txt", b"").await.unwrap();
        assert_eq!(header(&req.await.unwrap(), "content-length"), "0");
    }

    fn header(head: &str, name: &str) -> String {
        testing::header(head, name).unwrap_or_else(|| panic!("no {name} in {head}"))
    }

    #[tokio::test]
    async fn sas_get_is_read_only_and_verifies() {
        let s = AzureBlobStorage::new(cfg()).unwrap();
        let url = s
            .presigned_get_url("dir/a b.csv", Duration::from_secs(60))
            .await
            .unwrap();
        assert!(url.starts_with("https://acct.blob.core.windows.net/media/dir/a%20b.csv?"));
        assert_eq!(query(&url, "sp").as_deref(), Some("r"));
        assert_eq!(query(&url, "sr").as_deref(), Some("b"));
        assert_eq!(query(&url, "spr").as_deref(), Some("https"));
        assert_eq!(query(&url, "sv").as_deref(), Some(API_VERSION));
        // Re-sign what the URL claims, over the unencoded blob name.
        let se = query(&url, "se").unwrap();
        let want = s.sign(&sas_string(
            "r",
            &se,
            "/blob/acct/media/dir/a b.csv",
            "https",
        ));
        assert_eq!(query(&url, "sig").unwrap(), want);
    }

    /// A blob a browser would run downloads from the storage origin; others
    /// keep their stored type.
    #[tokio::test]
    async fn sas_get_downloads_active_types() {
        let s = AzureBlobStorage::new(cfg()).unwrap();
        let url = s
            .presigned_get_url("up/page.HTML", Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(query(&url, "rscd").as_deref(), Some("attachment"));
        assert_eq!(
            query(&url, "rsct").as_deref(),
            Some("application/octet-stream")
        );
        let se = query(&url, "se").unwrap();
        let want = s.sign(&sas_string_with(
            "r",
            &se,
            "/blob/acct/media/up/page.HTML",
            "https",
            Some(("attachment", "application/octet-stream")),
        ));
        assert_eq!(query(&url, "sig").unwrap(), want);
        for ext in crate::storage::ACTIVE_EXTENSIONS {
            let url = s
                .presigned_get_url(&format!("up/a.{ext}"), Duration::from_secs(60))
                .await
                .unwrap();
            assert_eq!(query(&url, "rscd").as_deref(), Some("attachment"), "{ext}");
        }
        let csv = s
            .presigned_get_url("up/a.csv", Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(query(&csv, "rscd"), None);
        assert_eq!(query(&csv, "rsct"), None);
    }

    #[tokio::test]
    async fn create_only_put_cannot_overwrite() {
        let s = AzureBlobStorage::new(cfg()).unwrap();
        let ttl = Duration::from_secs(60);
        let once = PutConditions::new().content_length(3).create_only();
        let url = s.presigned_put_url("k", ttl, &once).await.unwrap();
        assert_eq!(query(&url, "sp").as_deref(), Some("c"));
        let url = s
            .presigned_put_url("k", ttl, &PutConditions::new())
            .await
            .unwrap();
        assert_eq!(query(&url, "sp").as_deref(), Some("cw"));
    }

    #[tokio::test]
    async fn sas_expiry_is_capped_at_seven_days() {
        let s = AzureBlobStorage::new(cfg()).unwrap();
        let url = s
            .presigned_get_url("k", Duration::from_secs(30 * 86_400))
            .await
            .unwrap();
        let se = DateTime::parse_from_rfc3339(&query(&url, "se").unwrap()).unwrap();
        let days = (se.with_timezone(&Utc) - Utc::now()).num_hours();
        assert!((167..=168).contains(&days), "{days}h");
    }

    #[test]
    fn put_headers_name_the_blob_type() {
        let s = AzureBlobStorage::new(cfg()).unwrap();
        let h =
            s.presigned_put_headers(&PutConditions::new().content_type("text/csv").create_only());
        assert_eq!(
            h.get("x-ms-blob-type").map(String::as_str),
            Some("BlockBlob")
        );
        assert_eq!(h.get("if-none-match").map(String::as_str), Some("*"));
        assert_eq!(h.get("content-type").map(String::as_str), Some("text/csv"));
        assert!(!s.presigned_put_enforces_conditions());
    }

    /// Answer one request with `status`; yields the raw request head.
    async fn mock(status: u16) -> (String, tokio::task::JoinHandle<String>) {
        let (endpoint, task) = serve(status, String::new(), Vec::new()).await;
        let head = tokio::spawn(async move { task.await.unwrap().head });
        (format!("{endpoint}/acct"), head)
    }

    fn mock_storage(endpoint: String) -> AzureBlobStorage {
        AzureBlobStorage::new(AzureConfig {
            endpoint: Some(endpoint),
            ..cfg()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn put_signs_what_it_sends() {
        let (ep, req) = mock(201).await;
        let s = mock_storage(ep);
        s.save_with_content_type("a b.txt", b"txt", Some("text/plain"))
            .await
            .unwrap();
        let head = req.await.unwrap();
        let get = |name: &str| header(&head, name);
        assert!(head.starts_with("PUT /acct/media/a%20b.txt "), "{head}");
        assert_eq!(get("x-ms-blob-type"), "BlockBlob");
        let ms = vec![
            ("x-ms-blob-type", get("x-ms-blob-type")),
            ("x-ms-date", get("x-ms-date")),
            ("x-ms-version", get("x-ms-version")),
        ];
        let sts = shared_key_string(
            "PUT",
            get("content-length").parse().unwrap(),
            Some(&get("content-type")),
            None,
            &ms,
            "/acct/acct/media/a%20b.txt",
        );
        assert_eq!(
            get("authorization"),
            format!("SharedKey acct:{}", s.sign(&sts))
        );
    }

    /// Two pages: the first page's marker is sent for the second.
    #[tokio::test]
    async fn list_pages_with_the_marker_and_reads_metadata() {
        let page1 = "<EnumerationResults><Prefix>docs/</Prefix><Blobs><Blob><Name>docs/a.txt</Name>\
            <Properties><Last-Modified>Wed, 21 Oct 2015 07:28:00 GMT</Last-Modified><Etag>0x8D1</Etag>\
            <Content-Length>5</Content-Length><Content-Type>text/plain</Content-Type></Properties>\
            <Metadata><Owner>ann &amp; bo</Owner><empty /></Metadata></Blob></Blobs>\
            <NextMarker>m/1</NextMarker></EnumerationResults>";
        let page2 = "<EnumerationResults><Blobs><Blob><Name>docs/b&lt;1&gt;.txt</Name><Properties>\
            <Content-Length>0</Content-Length><Content-Type /></Properties><Metadata /></Blob>\
            </Blobs><NextMarker /></EnumerationResults>";
        let (ep, log) = serve_many(
            move |head: &str| {
                let body = if head.contains("marker=m%2F1") {
                    page2
                } else {
                    page1
                };
                (200, String::new(), body.as_bytes().to_vec())
            },
            None,
        )
        .await;
        let s = mock_storage(ep);
        let first = s.list("docs/", None, 2).await.unwrap();
        let a = &first.objects[0];
        assert_eq!((a.key.as_str(), a.meta.size), ("docs/a.txt", 5));
        assert_eq!(a.meta.content_type.as_deref(), Some("text/plain"));
        assert_eq!(
            a.meta.etag.as_deref(),
            Some("\"0x8D1\""),
            "quoted as in HEAD"
        );
        assert_eq!(a.meta.last_modified.unwrap().timestamp(), 1_445_412_480);
        assert_eq!(
            a.meta.metadata.iter().collect::<Vec<_>>(),
            [(&"owner".to_owned(), &"ann & bo".to_owned())]
        );
        assert_eq!(first.next.as_deref(), Some("m/1"));
        let second = s.list("docs/", first.next.as_deref(), 2).await.unwrap();
        assert_eq!(second.objects.len(), 1);
        assert_eq!(second.objects[0].key, "docs/b<1>.txt");
        assert_eq!(second.objects[0].meta.content_type, None);
        assert_eq!(second.next, None);
        let lines: Vec<_> = log
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.head.lines().next().unwrap().to_owned())
            .collect();
        assert_eq!(
            lines,
            [
                "GET /media?comp=list&include=metadata&maxresults=2&prefix=docs%2F&restype=container HTTP/1.1",
                "GET /media?comp=list&include=metadata&marker=m%2F1&maxresults=2&prefix=docs%2F&restype=container HTTP/1.1",
            ]
        );
        assert!(s.list("../", None, 2).await.is_err());
    }

    /// Metadata keys are element names: `Blob`, `NextMarker`, `Name` or
    /// `Content-Length` as keys must not change the page.
    #[tokio::test]
    async fn hostile_metadata_keys_cannot_steer_a_list() {
        let page = "<EnumerationResults><Blobs><Blob><Name>a.txt</Name><Properties>\
            <Content-Length>5</Content-Length><Content-Type /></Properties><Metadata>\
            <Blob>x</Blob><NextMarker>evil</NextMarker><Blobs>y</Blobs><Name>b</Name>\
            <Content-Type>text/html</Content-Type></Metadata></Blob>\
            <Blob><Name Encoded=\"true\">c%EF%BF%BEd.txt</Name><Properties>\
            <Content-Length>1</Content-Length></Properties></Blob></Blobs>\
            <NextMarker /></EnumerationResults>";
        let (ep, _log) = serve_many(
            move |_: &str| (200, String::new(), page.as_bytes().to_vec()),
            None,
        )
        .await;
        let got = mock_storage(ep).list("", None, 5).await.unwrap();
        let keys: Vec<_> = got.objects.iter().map(|o| o.key.as_str()).collect();
        assert_eq!(keys, ["a.txt", "c\u{FFFE}d.txt"]);
        assert_eq!(got.next, None, "a metadata NextMarker is not the marker");
        let a = &got.objects[0].meta;
        assert_eq!((a.size, a.content_type.as_deref()), (5, None));
        assert_eq!(
            a.metadata.get("nextmarker").map(String::as_str),
            Some("evil")
        );
        assert_eq!(a.metadata.len(), 5);
    }

    #[tokio::test]
    async fn head_reports_etag_date_and_own_metadata() {
        let extra = "etag: \"0x8D2\"\r\nlast-modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n\
                     x-ms-meta-owner: ann\r\n"
            .to_owned();
        let (ep, _log) = serve_many(move |_: &str| (200, extra.clone(), Vec::new()), None).await;
        let meta = mock_storage(ep).metadata("k").await.unwrap().unwrap();
        assert_eq!(meta.etag.as_deref(), Some("\"0x8D2\""));
        assert_eq!(meta.last_modified.unwrap().timestamp(), 1_445_412_480);
        assert_eq!(meta.metadata.get("owner").map(String::as_str), Some("ann"));
    }

    const SAS: &str = "sv=2021-08-06&sp=rwl&sig=SAS-SECRET%3D";

    /// A SAS storage aimed at `ep`; built with an https URL, as required.
    fn sas_storage(ep: &str) -> AzureBlobStorage {
        let mut s = AzureBlobStorage::new(AzureConfig::sas(
            "https://acct.blob.core.windows.net",
            format!("?{SAS}"),
            "media",
        ))
        .unwrap();
        s.origin = ep.to_owned();
        s
    }

    #[test]
    fn a_sas_needs_https_and_no_other_sign_in() {
        let cfg = AzureConfig::sas("https://acct.blob.core.windows.net", SAS, "media");
        assert_eq!(cfg.account, "acct");
        assert!(!format!("{cfg:?}").contains("SAS-SECRET"));
        let plain = AzureConfig::sas("http://acct.blob.core.windows.net", SAS, "media");
        assert!(AzureBlobStorage::new(plain).is_err());
        let both = AzureConfig {
            identity: Some(AzureIdentity::managed_identity()),
            ..cfg
        };
        assert!(AzureBlobStorage::new(both).is_err());
    }

    #[tokio::test]
    async fn a_sas_signs_every_call_and_no_presigned_url() {
        let (ep, log) = serve_many(|_: &str| (201, String::new(), Vec::new()), None).await;
        let s = sas_storage(&ep);
        s.save("a b.txt", b"x").await.unwrap();
        let head = log.lock().unwrap()[0].head.clone();
        let line = head.lines().next().unwrap();
        assert_eq!(line, format!("PUT /media/a%20b.txt?{SAS} HTTP/1.1"));
        assert!(
            !head.to_ascii_lowercase().contains("authorization"),
            "{head}"
        );
        let ttl = Duration::from_secs(60);
        assert_eq!(s.presigned_get_url("a.txt", ttl).await, None);
        let err = s.sas_url("a.txt", "r", ttl, None).await.unwrap_err();
        assert!(err.to_string().contains("SAS"), "{err}");
        assert!(!err.to_string().contains("SAS-SECRET"), "{err}");
    }

    /// A transport error never shows the URL, which carries the SAS.
    #[tokio::test]
    async fn a_sas_never_reaches_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ep = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let err = sas_storage(&ep).load("a.txt").await.unwrap_err();
        let text = format!("{err} {err:?}");
        assert!(text.starts_with("io error: http"), "{text}");
        assert!(
            !text.contains("SAS-SECRET") && !text.contains("/media/"),
            "{text}"
        );
    }

    /// A server that promises 100 bytes, sends 2 and hangs up, forever.
    async fn short_body_server() -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ep = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nab")
                    .await;
            }
        });
        ep
    }

    /// A body cut short names no URL either: the URL carries the SAS.
    #[tokio::test]
    async fn a_sas_never_reaches_a_body_error() {
        let s = sas_storage(&short_body_server().await);
        let load = s.load("a.txt").await.unwrap_err();
        let mut stream = s.load_stream("a.txt").await.unwrap();
        let streamed = loop {
            match futures_util::StreamExt::next(&mut stream).await {
                Some(Err(e)) => break e,
                Some(Ok(_)) => continue,
                None => panic!("the short body ended without an error"),
            }
        };
        let list = s.list("", None, 5).await.unwrap_err();
        for err in [load, streamed, list] {
            let text = format!("{err} {err:?}");
            assert!(text.contains("read body"), "{text}");
            assert!(
                !text.contains("SAS-SECRET") && !text.contains("/media"),
                "{text}"
            );
        }
    }

    #[tokio::test]
    async fn exists_is_false_only_on_404() {
        let (ep, _req) = mock(404).await;
        assert!(!mock_storage(ep).exists("a").await.unwrap());
        let (ep, _req) = mock(200).await;
        assert!(mock_storage(ep).exists("a").await.unwrap());
        for status in [403, 503] {
            let (ep, _req) = mock(status).await;
            assert!(mock_storage(ep).exists("a").await.is_err(), "{status}");
        }
    }

    fn pieces(data: &[u8], size: usize) -> ByteStream {
        let parts: Vec<_> = data
            .chunks(size)
            .map(|c| Ok(bytes::Bytes::copy_from_slice(c)))
            .collect();
        ByteStream::new(futures_util::stream::iter(parts))
    }

    fn sample(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// Shared Key signs the length and `If-None-Match`, not the body.
    #[tokio::test]
    async fn save_stream_signs_its_length_and_if_none_match() {
        let (ep, req) = serve(201, String::new(), Vec::new()).await;
        let s = mock_storage(format!("{ep}/acct"));
        let data = sample(150_000);
        let put = PutConditions::new()
            .content_type("text/csv")
            .content_length(150_000)
            .create_only();
        s.save_stream("a b.csv", 150_000, pieces(&data, 9_999), &put)
            .await
            .unwrap();
        let got = req.await.unwrap();
        let head = &got.head;
        let get = |name: &str| header(head, name);
        assert!(head.starts_with("PUT /acct/media/a%20b.csv "), "{head}");
        assert_eq!(get("content-length"), "150000");
        assert_eq!(get("if-none-match"), "*");
        assert_eq!(get("x-ms-blob-type"), "BlockBlob");
        assert!(
            !head.to_ascii_lowercase().contains("transfer-encoding"),
            "{head}"
        );
        let ms = vec![
            ("x-ms-blob-type", get("x-ms-blob-type")),
            ("x-ms-date", get("x-ms-date")),
            ("x-ms-version", get("x-ms-version")),
        ];
        let sts = shared_key_string(
            "PUT",
            150_000,
            Some("text/csv"),
            Some("*"),
            &ms,
            "/acct/acct/media/a%20b.csv",
        );
        assert_eq!(
            get("authorization"),
            format!("SharedKey acct:{}", s.sign(&sts))
        );
        assert_eq!(got.body, data);
    }

    /// Only 412 or 409 `BlobAlreadyExists` mean the blob is there; a
    /// lease 409 is another error.
    #[tokio::test]
    async fn create_only_save_stream_on_an_existing_blob_is_refused() {
        for (status, code, taken) in [
            (409, "BlobAlreadyExists", true),
            (412, "ConditionNotMet", true),
            (409, "LeaseIdMissing", false),
        ] {
            let extra = format!("x-ms-error-code: {code}\r\n");
            let (ep, _req) = serve(status, extra, Vec::new()).await;
            let err = mock_storage(format!("{ep}/acct"))
                .save_stream(
                    "k",
                    3,
                    pieces(b"abc", 3),
                    &PutConditions::new().create_only(),
                )
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string().contains("already exists"),
                taken,
                "{code}: {err}"
            );
        }
    }

    /// Refused before any request: the endpoint is never reached.
    #[tokio::test]
    async fn save_stream_refuses_what_a_block_blob_cannot_hold() {
        let s = mock_storage("http://127.0.0.1:9/acct".into());
        let err = s
            .save_stream(
                "k",
                MAX_BLOCK * 50_000 + 1,
                pieces(b"x", 1),
                &PutConditions::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("block blob holds"), "{err}");
        let err = s
            .save_stream(
                "k",
                3,
                pieces(b"abc", 3),
                &PutConditions::new().content_length(2),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does not match"), "{err}");
    }

    /// A body that fails or ends short never completes the request, so
    /// Azure stores nothing.
    #[tokio::test]
    async fn a_failed_or_short_stream_never_completes_the_upload() {
        let data = sample(300_000);
        for fail in [true, false] {
            let (ep, req) = serve(201, String::new(), Vec::new()).await;
            let first = bytes::Bytes::copy_from_slice(&data[..100_000]);
            let tail = if fail {
                Err(StorageError::Io("client went away".into()))
            } else {
                Ok(bytes::Bytes::new())
            };
            // Later, so the head and the first chunk are on the wire.
            let tail = futures_util::stream::once(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                tail
            });
            let body = ByteStream::new(futures_util::StreamExt::chain(
                futures_util::stream::iter([Ok(first)]),
                tail,
            ));
            let err = mock_storage(format!("{ep}/acct"))
                .save_stream("k", 300_000, body, &PutConditions::new())
                .await
                .unwrap_err();
            let want = if fail {
                "client went away"
            } else {
                "bytes declared"
            };
            assert!(err.to_string().contains(want), "{err}");
            let got = tokio::time::timeout(Duration::from_secs(5), req);
            let got = got.await.expect("no request was sent").unwrap();
            assert!(
                !got.head.is_empty() && got.body_len < got.declared,
                "fail {fail}: the server got the whole body"
            );
        }
    }

    #[tokio::test]
    async fn load_stream_streams_the_body_and_maps_404() {
        let data = sample(200_000);
        let (ep, _req) = serve(200, String::new(), data.clone()).await;
        let mut stream = mock_storage(format!("{ep}/acct"))
            .load_stream("a.bin")
            .await
            .unwrap();
        let mut got = Vec::new();
        while let Some(c) = futures_util::StreamExt::next(&mut stream).await {
            got.extend_from_slice(&c.unwrap());
        }
        assert_eq!(got, data);
        let (ep, _req) = serve(404, String::new(), Vec::new()).await;
        let err = mock_storage(format!("{ep}/acct"))
            .load_stream("a.bin")
            .await
            .unwrap_err();
        assert!(matches!(err, StorageError::NotFound(_)), "{err}");
    }

    /// The body is pulled only as fast as the server takes it.
    #[tokio::test]
    async fn save_stream_never_buffers_the_object() {
        let received = Arc::new(AtomicU64::new(0));
        let ahead = Arc::new(AtomicU64::new(0));
        let (ep, req) = serve_counted(201, String::new(), Vec::new(), Some(received.clone())).await;
        let body = paced_body(256, 1 << 20, received, ahead.clone());
        mock_storage(format!("{ep}/acct"))
            .save_stream("big.bin", 256 << 20, body, &PutConditions::new())
            .await
            .unwrap();
        let got = req.await.unwrap();
        assert_eq!(got.body_len, got.declared);
        let ahead = ahead.load(Ordering::SeqCst);
        assert!(ahead <= 16 << 20, "{ahead} bytes held");
    }

    /// Against a real Azure account or Azurite. Skipped unless
    /// `RUSTANGO_AZURE_TEST_ACCOUNT` / `_KEY` / `_CONTAINER` are set
    /// (and `_ENDPOINT` for Azurite).
    #[tokio::test]
    async fn live_round_trip_skipped_without_env() {
        let var = |k: &str| env::var(format!("RUSTANGO_AZURE_TEST_{k}")).ok();
        let (Some(account), Some(account_key), Some(container)) =
            (var("ACCOUNT"), var("KEY"), var("CONTAINER"))
        else {
            eprintln!(
                "skipping live Azure test — set RUSTANGO_AZURE_TEST_ACCOUNT / _KEY / _CONTAINER"
            );
            return;
        };
        let s = AzureBlobStorage::new(AzureConfig {
            account,
            account_key,
            container,
            endpoint: var("ENDPOINT"),
            identity: None,
            token_url: None,
            credential: None,
            sas: None,
        })
        .unwrap();
        s.create_container().await.expect("create container");
        assert!(!s.create_container().await.unwrap(), "second create");

        let key = format!("rustango-test/{} x.txt", uuid::Uuid::new_v4());
        s.save_with_content_type(&key, b"hello", Some("text/plain"))
            .await
            .expect("save");
        assert_eq!(s.load(&key).await.expect("load"), b"hello");
        let meta = s.metadata(&key).await.unwrap().unwrap();
        assert_eq!(meta.size, 5);
        assert_eq!(meta.content_type.as_deref(), Some("text/plain"));

        // The browser path: presigned PUT with the advertised headers, then GET.
        let http = crate::http::reqwest::client();
        let direct = format!("{key}.direct");
        let put = PutConditions::new()
            .content_type("text/csv")
            .content_length(3)
            .create_only();
        let url = s
            .presigned_put_url(&direct, Duration::from_secs(60), &put)
            .await
            .unwrap();
        let send = || {
            let mut req = http.put(&url).body("a,b");
            for (k, v) in s.presigned_put_headers(&put) {
                req = req.header(k, v);
            }
            req.send()
        };
        assert!(send().await.unwrap().status().is_success(), "presigned PUT");
        assert!(
            !send().await.unwrap().status().is_success(),
            "a create-only URL replaced the blob"
        );
        let get = s
            .presigned_get_url(&direct, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(
            http.get(&get).send().await.unwrap().text().await.unwrap(),
            "a,b"
        );

        // Streamed: create-only holds, a cut-short body stores nothing.
        let streamed = format!("{key}.streamed");
        let data = sample(3 << 20);
        let once = PutConditions::new()
            .content_type("application/octet-stream")
            .create_only();
        s.save_stream(&streamed, data.len() as u64, pieces(&data, 100_000), &once)
            .await
            .expect("save_stream");
        let err = s
            .save_stream(&streamed, 3, pieces(b"new", 3), &once)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        let mut got = Vec::new();
        let mut stream = s.load_stream(&streamed).await.expect("load_stream");
        while let Some(c) = futures_util::StreamExt::next(&mut stream).await {
            got.extend_from_slice(&c.unwrap());
        }
        assert_eq!(got, data);
        let cut = format!("{key}.cut");
        let short = pieces(&data[..1 << 20], 100_000);
        assert!(s
            .save_stream(&cut, data.len() as u64, short, &PutConditions::new())
            .await
            .is_err());
        assert!(
            !s.exists(&cut).await.unwrap(),
            "a cut-short upload was stored"
        );

        for k in [&key, &direct, &streamed] {
            s.delete(k).await.expect("delete");
            assert!(!s.exists(k).await.unwrap());
        }
        s.delete(&key).await.expect("delete is idempotent");
    }

    // -------- block uploads --------

    /// Blocks of 50,000 bytes: 5 cover anything up to 250,000.
    const SMALL: Split = Split {
        max_single: 100_000,
        min_part: 10_000,
        max_parts: 5,
    };

    fn request_line(s: &Served) -> String {
        s.head.lines().next().unwrap_or_default().to_owned()
    }

    /// A container that takes blocks; `list` answers Put Block List and
    /// `block` overrides the answer to a block by index.
    fn container(
        list: Reply,
        block: impl Fn(usize) -> Option<Reply> + Send + Sync + 'static,
    ) -> impl Fn(&str) -> Reply + Send + Sync + 'static {
        let n = std::sync::atomic::AtomicUsize::new(0);
        move |head: &str| {
            let line = head.lines().next().unwrap_or_default();
            if line.contains("comp=blocklist") {
                list.clone()
            } else if line.contains("comp=block") {
                let i = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                block(i).unwrap_or((201, String::new(), Vec::new()))
            } else if line.starts_with("PUT ") {
                (201, String::new(), Vec::new())
            } else {
                (404, String::new(), Vec::new())
            }
        }
    }

    fn created() -> Reply {
        (201, String::new(), Vec::new())
    }

    fn block_storage(ep: &str, split: Split) -> AzureBlobStorage {
        let mut s = mock_storage(format!("{ep}/acct"));
        s.blocks = split;
        s
    }

    fn served(log: &std::sync::Mutex<Vec<Served>>) -> Vec<Served> {
        std::mem::take(&mut *log.lock().unwrap())
    }

    fn committed(log: &[Served]) -> bool {
        log.iter()
            .any(|s| request_line(s).contains("comp=blocklist"))
    }

    #[test]
    fn fifty_thousand_blocks_cover_the_largest_blob() {
        let most = MAX_BLOCK * 50_000;
        let block = BLOCKS.part_size(most);
        assert!(
            most.div_ceil(block) <= 50_000 && block <= MAX_BLOCK,
            "{block}"
        );
        assert_eq!(BLOCKS.part_size(MAX_PUT_BLOB + 1), 64 << 20);
        assert_eq!(BLOCKS.max_single, MAX_PUT_BLOB);
    }

    /// Above one Put Blob: blocks under one fresh id prefix, then a signed
    /// list with the type and `If-None-Match`.
    #[tokio::test]
    async fn block_upload_stages_blocks_then_commits_the_list() {
        let (ep, log) = serve_many(container(created(), |_| None), None).await;
        let s = block_storage(&ep, SMALL);
        let data = sample(250_000);
        let put = PutConditions::new()
            .content_type("text/csv")
            .content_length(250_000)
            .create_only();
        s.save_stream("a b.csv", 250_000, pieces(&data, 9_999), &put)
            .await
            .unwrap();
        let log = served(&log);
        assert!(
            request_line(&log[0]).starts_with("HEAD "),
            "{}",
            log[0].head
        );
        let (blocks, list) = (&log[1..6], &log[6]);
        assert_eq!(log.len(), 7);
        let mut ids = Vec::new();
        let mut sent = Vec::new();
        for b in blocks {
            let line = request_line(b);
            let id = line
                .split(['?', '&', ' '])
                .find_map(|p| p.strip_prefix("blockid="))
                .unwrap();
            let id = url_codec::percent_decode_path(id);
            assert!(
                testing::header(&b.head, "if-none-match").is_none(),
                "{}",
                b.head
            );
            assert_eq!(b.body.len(), 50_000);
            sent.extend_from_slice(&b.body);
            ids.push(id);
        }
        assert_eq!(sent, data);
        let names: Vec<_> = ids
            .iter()
            .map(|id| String::from_utf8(B64.decode(id).unwrap()).unwrap())
            .collect();
        let prefix = names[0].split_once('-').unwrap().0;
        for (i, name) in names.iter().enumerate() {
            assert_eq!(name, &format!("{prefix}-{i:05}"));
        }
        assert!(ids.iter().all(|id| id.len() == ids[0].len()));

        let head = &list.head;
        let get = |name: &str| header(head, name);
        assert!(
            head.starts_with("PUT /acct/media/a%20b.csv?comp=blocklist "),
            "{head}"
        );
        assert_eq!(get("if-none-match"), "*");
        assert_eq!(get("x-ms-blob-content-type"), "text/csv");
        let latest: String = ids
            .iter()
            .map(|id| format!("<Latest>{id}</Latest>"))
            .collect();
        assert_eq!(
            String::from_utf8(list.body.clone()).unwrap(),
            format!(r#"<?xml version="1.0" encoding="utf-8"?><BlockList>{latest}</BlockList>"#)
        );
        let ms = vec![
            ("x-ms-blob-content-type", get("x-ms-blob-content-type")),
            ("x-ms-date", get("x-ms-date")),
            ("x-ms-version", get("x-ms-version")),
        ];
        let sts = shared_key_string(
            "PUT",
            list.body.len() as u64,
            None,
            Some("*"),
            &ms,
            "/acct/acct/media/a%20b.csv\ncomp:blocklist",
        );
        assert_eq!(
            get("authorization"),
            format!("SharedKey acct:{}", s.sign(&sts))
        );
    }

    /// `save_stream` keeps one Put Blob up to the limit, blocks above.
    #[tokio::test]
    async fn save_stream_stages_blocks_only_above_one_put_blob() {
        for (len, blocks) in [(100_000usize, false), (100_001, true)] {
            let (ep, log) = serve_many(container(created(), |_| None), None).await;
            block_storage(&ep, SMALL)
                .save_stream(
                    "k",
                    len as u64,
                    pieces(&sample(len), 7_000),
                    &PutConditions::new(),
                )
                .await
                .unwrap();
            assert_eq!(committed(&served(&log)), blocks, "{len}");
        }
    }

    /// A failed block, or a body of another size, never commits a list.
    #[tokio::test]
    async fn a_failed_block_or_odd_body_never_commits() {
        let fail = |i| (i == 1).then(|| (500, String::new(), Vec::new()));
        let (ep, log) = serve_many(container(created(), fail), None).await;
        let err = block_storage(&ep, SMALL)
            .save_stream(
                "k",
                250_000,
                pieces(&sample(250_000), 9_999),
                &PutConditions::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"), "{err}");
        assert!(!committed(&served(&log)), "committed after a failed block");
        for (real, want) in [(180_000usize, "ended after"), (260_000, "longer than")] {
            let (ep, log) = serve_many(container(created(), |_| None), None).await;
            let err = block_storage(&ep, SMALL)
                .save_stream(
                    "k",
                    250_000,
                    pieces(&sample(real), 9_999),
                    &PutConditions::new(),
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains(want), "{real}: {err}");
            assert!(!committed(&served(&log)), "{real}: committed");
        }
    }

    #[tokio::test]
    async fn create_only_block_list_on_a_taken_blob_is_refused() {
        for (status, code, taken) in [
            (409, "BlobAlreadyExists", true),
            (412, "ConditionNotMet", true),
            (409, "LeaseIdMissing", false),
        ] {
            let list = (status, format!("x-ms-error-code: {code}\r\n"), Vec::new());
            let (ep, _log) = serve_many(container(list, |_| None), None).await;
            let err = block_storage(&ep, SMALL)
                .save_stream(
                    "k",
                    150_000,
                    pieces(&sample(150_000), 9_999),
                    &PutConditions::new().create_only(),
                )
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string().contains("already exists"),
                taken,
                "{code}: {err}"
            );
        }
    }

    /// Blocks stream as they arrive: memory stays well under one block.
    #[tokio::test]
    async fn block_upload_never_buffers_a_block() {
        let received = Arc::new(AtomicU64::new(0));
        let ahead = Arc::new(AtomicU64::new(0));
        let (ep, log) = serve_many(container(created(), |_| None), Some(received.clone())).await;
        let split = Split {
            max_single: 8 << 20,
            min_part: 32 << 20,
            max_parts: 50_000,
        };
        let body = paced_body(128, 1 << 20, received, ahead.clone());
        block_storage(&ep, split)
            .save_stream("k", 128 << 20, body, &PutConditions::new())
            .await
            .unwrap();
        let blocks: Vec<_> = served(&log)
            .into_iter()
            .filter(|s| request_line(s).contains("comp=block "))
            .map(|s| s.body_len)
            .collect();
        assert_eq!(blocks, [32 << 20; 4]);
        let ahead = ahead.load(Ordering::SeqCst);
        assert!(ahead <= 16 << 20, "{ahead} bytes held");
    }

    /// Against Azurite or Azure, blocks of 1 MiB. Skipped unless
    /// `RUSTANGO_AZURE_TEST_*` is set.
    #[tokio::test]
    async fn live_block_upload_skipped_without_env() {
        let var = |k: &str| env::var(format!("RUSTANGO_AZURE_TEST_{k}")).ok();
        let (Some(account), Some(account_key), Some(container)) =
            (var("ACCOUNT"), var("KEY"), var("CONTAINER"))
        else {
            eprintln!("skipping live Azure block test — set RUSTANGO_AZURE_TEST_ACCOUNT / _KEY / _CONTAINER");
            return;
        };
        let mut s = AzureBlobStorage::new(AzureConfig {
            account,
            account_key,
            container,
            endpoint: var("ENDPOINT"),
            identity: None,
            token_url: None,
            credential: None,
            sas: None,
        })
        .unwrap();
        s.blocks = Split {
            max_single: 2 << 20,
            min_part: 1 << 20,
            max_parts: 50_000,
        };
        s.create_container().await.expect("create container");
        let key = format!("rustango-test/{} blocks.bin", uuid::Uuid::new_v4());
        let data = sample((3 << 20) + 1234);
        let once = PutConditions::new().content_type("text/csv").create_only();
        s.save_stream(&key, data.len() as u64, pieces(&data, 100_000), &once)
            .await
            .expect("block save_stream");
        assert_eq!(s.load(&key).await.unwrap(), data);
        let meta = s.metadata(&key).await.unwrap().unwrap();
        assert_eq!(meta.size, data.len() as u64);
        assert_eq!(meta.content_type.as_deref(), Some("text/csv"));
        // Without `create_only` the blob is replaced.
        let new = sample(3 << 20);
        s.save_stream(
            &key,
            new.len() as u64,
            pieces(&new, 100_000),
            &PutConditions::new(),
        )
        .await
        .expect("overwrite");
        // Past the pre-check, so the list's `If-None-Match` decides.
        let newer = sample((3 << 20) + 7);
        let err = s
            .commit_blocks(&key, newer.len() as u64, pieces(&newer, 100_000), &once)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(
            s.load(&key).await.unwrap(),
            new,
            "the list replaced the blob"
        );
        let cut = format!("{key}.cut");
        let short = pieces(&data[..(2 << 20) + 10], 100_000);
        assert!(s
            .save_stream(&cut, data.len() as u64, short, &PutConditions::new())
            .await
            .is_err());
        assert!(
            !s.exists(&cut).await.unwrap(),
            "a cut-short upload was stored"
        );
        s.delete(&key).await.unwrap();
    }
}

#[cfg(test)]
mod entra_tests {
    use super::super::transport::testing::{serve_many, Reply, Served};
    use super::*;
    use crate::http::url_codec;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const KEY_B64: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";

    fn dk() -> DelegationKey {
        DelegationKey {
            oid: "11111111-1111-1111-1111-111111111111".into(),
            tid: "22222222-2222-2222-2222-222222222222".into(),
            start: "2030-01-01T00:00:00Z".into(),
            expiry: "2030-01-07T00:00:00Z".into(),
            service: "b".into(),
            version: "2021-08-06".into(),
            value: B64.decode(KEY_B64).unwrap(),
            expires: DateTime::parse_from_rfc3339("2030-01-07T00:00:00Z")
                .unwrap()
                .into(),
        }
    }

    /// Field by field per the user delegation SAS layout (2020-12-06 and later),
    /// signature computed independently with HMAC-SHA256 over the decoded key.
    #[test]
    fn delegation_sas_string_matches_the_documented_layout() {
        let sts = delegation_sas_string(
            "r",
            "2030-01-02T03:04:05Z",
            "/blob/acct/media/dir/a.csv",
            "https",
            None,
            &dk(),
        );
        let want = [
            "r",
            "",
            "2030-01-02T03:04:05Z",
            "/blob/acct/media/dir/a.csv",
            "11111111-1111-1111-1111-111111111111",
            "22222222-2222-2222-2222-222222222222",
            "2030-01-01T00:00:00Z",
            "2030-01-07T00:00:00Z",
            "b",
            "2021-08-06",
            "",
            "",
            "",
            "",
            "https",
            "2021-08-06",
            "b",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
        ]
        .join("\n");
        assert_eq!(sts, want);
        assert_eq!(sts.matches('\n').count(), 23);
        let sig = B64.encode(hmac_sha256(&dk().value, sts.as_bytes()));
        assert_eq!(sig, "pPGyTa8sSrL+Hd1RH+av/XFXG5MdAcR2d16HHWUTJSk=");
    }

    fn key_xml(lives: i64) -> String {
        let now = Utc::now();
        let ts = |d: i64| {
            (now + chrono::Duration::seconds(d))
                .format(TS_FMT)
                .to_string()
        };
        format!(
            "<?xml version=\"1.0\"?><UserDelegationKey><SignedOid>oid-1</SignedOid>\
             <SignedTid>tid-1</SignedTid><SignedStart>{}</SignedStart>\
             <SignedExpiry>{}</SignedExpiry><SignedService>b</SignedService>\
             <SignedVersion>2021-08-06</SignedVersion><Value>{KEY_B64}</Value></UserDelegationKey>",
            ts(0),
            ts(lives)
        )
    }
    const TS_FMT: &str = "%Y-%m-%dT%H:%M:%SZ";

    /// Token endpoint at `/token` (a new token per call, `expires_in` as a
    /// string like IMDS), key endpoint at `/`, blobs reject `tok1`.
    async fn cloud(reject_first_token: bool) -> (String, Arc<Mutex<Vec<Served>>>) {
        cloud_with_keys(reject_first_token, 6 * 86_400).await
    }

    /// [`cloud`], its delegation keys ending `lives` seconds from now.
    async fn cloud_with_keys(
        reject_first_token: bool,
        lives: i64,
    ) -> (String, Arc<Mutex<Vec<Served>>>) {
        let n = Arc::new(AtomicUsize::new(0));
        serve_many(
            move |head: &str| -> Reply {
                let head = head.to_ascii_lowercase();
                if head.starts_with("get /token") || head.starts_with("post /token") {
                    let i = n.fetch_add(1, Ordering::SeqCst) + 1;
                    let body = format!("{{\"access_token\":\"tok{i}\",\"expires_in\":\"3600\"}}");
                    (200, String::new(), body.into_bytes())
                } else if reject_first_token && head.contains("bearer tok1") {
                    (401, String::new(), Vec::new())
                } else if head.starts_with("post /?comp=userdelegationkey") {
                    (200, String::new(), key_xml(lives).into_bytes())
                } else {
                    (201, String::new(), Vec::new())
                }
            },
            None,
        )
        .await
    }

    fn storage(ep: &str, identity: AzureIdentity) -> AzureBlobStorage {
        storage_in(ep, identity, "media")
    }

    fn storage_in(ep: &str, identity: AzureIdentity, container: &str) -> AzureBlobStorage {
        let mut s = AzureBlobStorage::new(AzureConfig {
            endpoint: Some(ep.to_owned()),
            ..AzureConfig::entra("acct", identity.clone(), container)
        })
        .unwrap();
        // Not the process environment: no App Service variables.
        s.auth = Auth::entra(AzureCredential::for_test(
            identity,
            &format!("{ep}/token"),
            None,
        ));
        s
    }

    fn heads(log: &Mutex<Vec<Served>>, prefix: &str) -> Vec<String> {
        log.lock()
            .unwrap()
            .iter()
            .map(|s| s.head.clone())
            .filter(|h| h.to_ascii_lowercase().starts_with(prefix))
            .collect()
    }

    #[tokio::test]
    async fn managed_identity_token_is_fetched_once_and_cached() {
        let (ep, log) = cloud(false).await;
        let s = storage(
            &ep,
            AzureIdentity::ManagedIdentity {
                client_id: Some("cid-1".into()),
            },
        );
        s.save("a.txt", b"x").await.unwrap();
        s.save("b.txt", b"y").await.unwrap();
        let tokens = heads(&log, "get /token");
        assert_eq!(tokens.len(), 1, "{tokens:?}");
        let h = tokens[0].to_ascii_lowercase();
        assert!(
            h.contains("resource=https%3a%2f%2fstorage.azure.com%2f"),
            "{h}"
        );
        assert!(h.contains("client_id=cid-1"), "{h}");
        assert!(h.contains("metadata: true"), "{h}");
        for put in heads(&log, "put ") {
            let put = put.to_ascii_lowercase();
            assert!(put.contains("authorization: bearer tok1"), "{put}");
            assert!(!put.contains("sharedkey"), "{put}");
        }
    }

    /// The managed-identity request line, byte for byte, on both endpoints.
    #[tokio::test]
    async fn managed_identity_asks_for_the_storage_resource_with_its_slash() {
        let (ep, log) = cloud(false).await;
        let id = AzureIdentity::ManagedIdentity {
            client_id: Some("cid-1".into()),
        };
        storage(&ep, id.clone()).save("a.txt", b"x").await.unwrap();
        let mut s = storage(&ep, id);
        s.auth = Auth::entra(AzureCredential::for_test(
            AzureIdentity::managed_identity(),
            &format!("{ep}/token"),
            Some(("http://unused".into(), "hdr-1".into())),
        ));
        s.save("b.txt", b"x").await.unwrap();
        let lines: Vec<String> = heads(&log, "get /token")
            .iter()
            .map(|h| h.lines().next().unwrap().to_owned())
            .collect();
        assert_eq!(
            lines,
            [
                "GET /token?api-version=2018-02-01&resource=https%3A%2F%2Fstorage.azure.com%2F&client_id=cid-1 HTTP/1.1",
                "GET /token?api-version=2019-08-01&resource=https%3A%2F%2Fstorage.azure.com%2F HTTP/1.1",
            ]
        );
    }

    #[tokio::test]
    async fn client_secret_posts_a_form_with_the_storage_scope() {
        let (ep, log) = cloud(false).await;
        let s = storage(
            &ep,
            AzureIdentity::ClientSecret {
                tenant_id: "tenant-1".into(),
                client_id: "cid".into(),
                client_secret: "s3cr&t".into(),
            },
        );
        s.save("a.txt", b"x").await.unwrap();
        let log = log.lock().unwrap();
        let post = log
            .iter()
            .find(|s| s.head.to_ascii_lowercase().starts_with("post /token"))
            .expect("token POST");
        let body = String::from_utf8_lossy(&post.body).into_owned();
        assert!(body.contains("grant_type=client_credentials"), "{body}");
        assert!(body.contains("client_secret=s3cr%26t"), "{body}");
        assert!(
            body.contains("scope=https%3A%2F%2Fstorage.azure.com%2F.default"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_401_fetches_a_fresh_token_and_retries_once() {
        let (ep, log) = cloud(true).await;
        let s = storage(&ep, AzureIdentity::managed_identity());
        s.save("a.txt", b"x").await.unwrap();
        assert_eq!(heads(&log, "get /token").len(), 2);
        let puts = heads(&log, "put ");
        assert_eq!(puts.len(), 2, "{puts:?}");
        assert!(puts[0].to_ascii_lowercase().contains("bearer tok1"));
        assert!(puts[1].to_ascii_lowercase().contains("bearer tok2"));
    }

    /// Two calls refused with the same token fetch one new token, not two.
    #[tokio::test]
    async fn concurrent_401s_share_one_new_token() {
        let (ep, log) = cloud(true).await;
        let s = storage(&ep, AzureIdentity::managed_identity());
        let (a, b) = tokio::join!(s.save("a.txt", b"x"), s.save("b.txt", b"y"));
        a.unwrap();
        b.unwrap();
        assert_eq!(heads(&log, "get /token").len(), 2);
        assert_eq!(heads(&log, "put ").len(), 4);
    }

    /// One credential for storage and other calls: one token between them.
    #[tokio::test]
    async fn a_shared_credential_shares_its_token() {
        let (ep, log) = cloud(false).await;
        let cred = AzureCredential::for_test(
            AzureIdentity::managed_identity(),
            &format!("{ep}/token"),
            None,
        );
        let s = AzureBlobStorage::new(AzureConfig {
            endpoint: Some(ep.clone()),
            ..AzureConfig::with_credential("acct", cred.clone(), "media")
        })
        .unwrap();
        s.save("a.txt", b"x").await.unwrap();
        let t = cred.token_for(SCOPE, RESOURCE).await.unwrap();
        assert_eq!(t.secret(), "tok1");
        assert_eq!(heads(&log, "get /token").len(), 1);
        let both = AzureConfig {
            identity: Some(AzureIdentity::managed_identity()),
            ..AzureConfig::with_credential("acct", cred, "media")
        };
        assert!(AzureBlobStorage::new(both).is_err());
    }

    /// No key lives as long as a 7-day link, so each link fetched its own.
    #[tokio::test]
    async fn seven_day_links_share_one_key() {
        let (ep, log) = cloud_with_keys(false, 7 * 86_400 - 3_600).await;
        let s = storage(&ep, AzureIdentity::managed_identity());
        let week = Duration::from_secs(7 * 86_400);
        s.presigned_get_url("a.csv", week).await.unwrap();
        s.presigned_get_url("b.csv", week).await.unwrap();
        assert_eq!(heads(&log, "post /?comp=userdelegationkey").len(), 1);
    }

    #[tokio::test]
    async fn presigned_urls_are_user_delegation_sas_with_one_cached_key() {
        let (ep, log) = cloud(false).await;
        let s = storage(&ep, AzureIdentity::managed_identity());
        let ttl = Duration::from_secs(3600);
        let url = s.presigned_get_url("dir/a.csv", ttl).await.unwrap();
        let put = s
            .presigned_put_url("dir/b.csv", ttl, &PutConditions::new())
            .await
            .unwrap();
        assert_eq!(heads(&log, "post /?comp=userdelegationkey").len(), 1);
        assert_eq!(heads(&log, "get /token").len(), 1);
        let q = |u: &str, n: &str| {
            u.split_once('?')
                .unwrap()
                .1
                .split('&')
                .find_map(|p| p.strip_prefix(&format!("{n}=")))
                .map(url_codec::percent_decode_path)
        };
        assert_eq!(q(&url, "skoid").as_deref(), Some("oid-1"));
        assert_eq!(q(&url, "sktid").as_deref(), Some("tid-1"));
        assert_eq!(q(&url, "sks").as_deref(), Some("b"));
        assert_eq!(q(&put, "sp").as_deref(), Some("cw"));
        // Re-sign what the URL claims with the delegation key.
        let key = DelegationKey {
            oid: q(&url, "skoid").unwrap(),
            tid: q(&url, "sktid").unwrap(),
            start: q(&url, "skt").unwrap(),
            expiry: q(&url, "ske").unwrap(),
            service: q(&url, "sks").unwrap(),
            version: q(&url, "skv").unwrap(),
            ..dk()
        };
        let sts = delegation_sas_string(
            "r",
            &q(&url, "se").unwrap(),
            "/blob/acct/media/dir/a.csv",
            "",
            None,
            &key,
        );
        assert_eq!(
            q(&url, "sig").unwrap(),
            B64.encode(hmac_sha256(&key.value, sts.as_bytes()))
        );
        // The key request is bearer-authenticated and names its validity.
        let k = log
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.head.starts_with("POST /?comp=userdelegationkey"))
            .map(|s| {
                (
                    s.head.to_ascii_lowercase(),
                    String::from_utf8_lossy(&s.body).into_owned(),
                )
            })
            .unwrap();
        assert!(k.0.contains("authorization: bearer tok1"), "{}", k.0);
        assert!(
            k.1.contains("<KeyInfo><Start>") && k.1.contains("<Expiry>"),
            "{}",
            k.1
        );
    }

    /// Two storages on one account, one container each: every SAS names
    /// and signs its own container, never the other's.
    #[tokio::test]
    async fn each_containers_sas_names_its_own_container() {
        let (ep, _log) = cloud(false).await;
        let ttl = Duration::from_secs(3600);
        let q = |u: &str, n: &str| {
            u.split_once('?')
                .unwrap()
                .1
                .split('&')
                .find_map(|p| p.strip_prefix(&format!("{n}=")))
                .map(url_codec::percent_decode_path)
                .unwrap()
        };
        let signs = |url: &str, container: &str| {
            let key = DelegationKey {
                oid: q(url, "skoid"),
                tid: q(url, "sktid"),
                start: q(url, "skt"),
                expiry: q(url, "ske"),
                service: q(url, "sks"),
                version: q(url, "skv"),
                ..dk()
            };
            let sts = delegation_sas_string(
                "r",
                &q(url, "se"),
                &format!("/blob/acct/{container}/a.csv"),
                "",
                None,
                &key,
            );
            q(url, "sig") == B64.encode(hmac_sha256(&key.value, sts.as_bytes()))
        };
        let (a, b) = ("authx-a", "authx-b");
        let url_a = storage_in(&ep, AzureIdentity::managed_identity(), a)
            .presigned_get_url("a.csv", ttl)
            .await
            .unwrap();
        let url_b = storage_in(&ep, AzureIdentity::managed_identity(), b)
            .presigned_get_url("a.csv", ttl)
            .await
            .unwrap();
        assert!(url_a.contains(&format!("/{a}/a.csv?")), "{url_a}");
        assert!(url_b.contains(&format!("/{b}/a.csv?")), "{url_b}");
        assert!(signs(&url_a, a) && !signs(&url_a, b));
        assert!(signs(&url_b, b) && !signs(&url_b, a));
    }

    #[test]
    fn debug_never_shows_a_secret() {
        let id = AzureIdentity::ClientSecret {
            tenant_id: "t".into(),
            client_id: "c".into(),
            client_secret: "TOP-SECRET".into(),
        };
        let cfg = AzureConfig::entra("acct", id.clone(), "media");
        let entra = AzureCredential::for_test(
            id.clone(),
            "http://x",
            Some(("http://x".into(), "HDR-SECRET".into())),
        );
        let all = format!("{:?} {cfg:?} {entra:?} {:?}", id.clone(), {
            let mut k = dk();
            k.value = b"KEY-SECRET".to_vec();
            k
        });
        for secret in ["TOP-SECRET", "HDR-SECRET", "KEY-SECRET", KEY_B64] {
            assert!(!all.contains(secret), "{all}");
        }
    }

    #[test]
    fn a_tenant_id_cannot_inject_a_path() {
        let bad = AzureIdentity::ClientSecret {
            tenant_id: "x/../y".into(),
            client_id: "c".into(),
            client_secret: "s".into(),
        };
        assert!(AzureBlobStorage::new(AzureConfig::entra("acct", bad, "media")).is_err());
    }
}
