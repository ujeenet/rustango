//! Passkey / WebAuthn support.
//!
//! Credential storage (the `rustango_webauthn_credentials` table and a
//! small store API) plus the registration and authentication ceremonies.
//!
//! ## Design
//!
//! - **No OpenSSL.** The ceremony layer (CBOR attestation parsing +
//!   ES256 assertion verification) uses `ciborium` + `ring`, the same
//!   ES256 verifier the SSO JWKS check uses, *not* `webauthn-rs` (which
//!   pulls `openssl`).
//! - **Operator-managed table** (`#[rustango(managed = false)]`),
//!   bootstrapped idempotently via [`ensure_table`] (the `audit` /
//!   `totp_store` pattern), so it never enters the migration graph.
//! - A user may register **several** passkeys (laptop, phone, security
//!   key), so the PK is a surrogate `id`; lookups are by `user_id` (list)
//!   or `credential_id` (the unique handle the authenticator returns at
//!   assertion time).
//!
//! Gated behind the `passkey` feature; builds without it are unchanged.
//!
//! ## User verification and PRF
//!
//! [`RegistrationOptions`](crate::auth::passkey::RegistrationOptions) and [`AuthenticationOptions`](crate::auth::passkey::AuthenticationOptions) ask for
//! `userVerification: "required"` by default, and for PRF with `.prf()` /
//! `.prf_salt(..)`. Pass the same [`UserVerification`](crate::auth::passkey::UserVerification)
//! to `verify_registration` / `verify_authentication`, which refuse a
//! touch-only key under `Required`. The browser gets base64url fields;
//! decode them before calling the API:
//!
//! ```text
//! const b64 = s => Uint8Array.from(atob(s.replace(/-/g, "+").replace(/_/g, "/")), c => c.charCodeAt(0));
//! const prf = opts.extensions?.prf;
//! if (prf?.eval) prf.eval.first = b64(prf.eval.first);
//! for (const v of Object.values(prf?.evalByCredential ?? {})) v.first = b64(v.first);
//! opts.challenge = b64(opts.challenge);
//! (opts.allowCredentials ?? []).forEach(c => c.id = b64(c.id));
//! const cred = await navigator.credentials.get({ publicKey: opts });
//! const key = cred.getClientExtensionResults().prf?.results?.first; // stays in the browser
//! ```
//!
//! [`ensure_table`]: crate::auth::passkey::ensure_table

#[cfg(any(feature = "admin", feature = "tenancy"))]
use crate::orm::shortcuts::PkShortcuts as _;
pub mod ceremony;
pub mod error;
pub mod session;
// WebAuthn parsing building blocks; the ceremony functions are the API.
#[doc(hidden)]
pub mod verify;

pub use ceremony::{
    authentication_options_json, generate_challenge, registration_options_json,
    verify_authentication, verify_registration, AuthenticationOptions, AuthenticationOutcome,
    RegistrationOptions, RegistrationOutcome, UserVerification,
};
pub use error::PasskeyError;
pub use session::{open_challenge, seal_challenge, CeremonyPurpose, CHALLENGE_TTL};
pub use verify::Es256Key;

#[cfg(any(feature = "admin", feature = "tenancy"))]
use crate::auth::signed_cookie;
use crate::migrate::SchemaSnapshot;
#[cfg(all(feature = "admin", feature = "tenancy"))]
use crate::sql::{self, PoolTx};
use crate::sql::{Auto, ExecError, Pool};
use crate::Model;
use chrono::Utc;

/// One registered WebAuthn credential (passkey). `public_key` holds the
/// COSE-encoded public key bytes captured at registration; `sign_count`
/// is the authenticator's signature counter, bumped on each assertion to
/// detect cloned authenticators.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_webauthn_credentials",
    app = "passkey",
    access = "never",
    managed = false
)]
pub struct WebauthnCredential {
    /// Surrogate primary key (a user may have many credentials).
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    /// The owning user's id.
    #[rustango(index)]
    #[rustango(help_text = "The user who registered the passkey.")]
    #[rustango(verbose_name = "User")]
    pub user_id: i64,
    /// Base64url (no padding) of the raw credential id the authenticator
    /// returns — the unique handle used to look the credential up at
    /// assertion time.
    #[rustango(max_length = 255, unique)]
    #[rustango(help_text = "The authenticator's id for the passkey, base64url.")]
    #[rustango(verbose_name = "Credential id")]
    pub credential_id: String,
    /// COSE-encoded public key bytes captured at registration.
    #[rustango(help_text = "The passkey's public key.")]
    #[rustango(verbose_name = "Public key")]
    pub public_key: Vec<u8>,
    /// Authenticator signature counter (replay / clone detection).
    #[rustango(default = "0")]
    #[rustango(help_text = "The authenticator's counter, to spot a cloned key.")]
    #[rustango(verbose_name = "Sign count")]
    pub sign_count: i64,
    /// Optional user-facing label ("MacBook Touch ID", "YubiKey 5").
    #[rustango(max_length = 64, default = "''")]
    #[rustango(help_text = "Name the user gave it, e.g. `YubiKey 5`.")]
    #[rustango(verbose_name = "Label")]
    pub label: String,
    /// When the credential was registered.
    #[rustango(default = "now()")]
    #[rustango(help_text = "When the passkey was registered.")]
    #[rustango(verbose_name = "Created at")]
    pub created_at: chrono::DateTime<Utc>,
}

/// Idempotently create the `rustango_webauthn_credentials` table for the
/// active backend.
///
/// Drift-free: the DDL (+ the `credential_id` UNIQUE and the `user_id`
/// index) is rendered from `WebauthnCredential::SCHEMA` through the
/// migration engine's dialect emitter — the same path
/// `makemigrations`/`migrate` use — instead of hand-written per-dialect
/// strings. The model is `managed = false` (deliberately ensure-based,
/// outside the migration set), so this helper is its only DDL path.
///
/// # Errors
/// Driver / SQL failures (other than the duplicate-object errors this
/// swallows to stay idempotent).
pub async fn ensure_table(pool: &Pool) -> Result<(), ExecError> {
    crate::migrate::apply_idempotent(pool, &bootstrap_snapshot()).await?;
    Ok(())
}

/// The table as [`ensure_table`] creates it.
pub(crate) fn bootstrap_snapshot() -> SchemaSnapshot {
    use crate::core::Model as _;
    SchemaSnapshot::from_models_forced(&[WebauthnCredential::SCHEMA])
}

// Passkey sign-in reads it from the first login; each tenant holds its own.
inventory::submit! {
    crate::migrate::ensure::BootstrapTable {
        table: <WebauthnCredential as crate::core::Model>::SCHEMA.table,
        holder: crate::migrate::ensure::BootstrapHolder::Tenant,
        ensure: |pool| Box::pin(ensure_table(pool)),
        ddl: |d| crate::migrate::ensure::idempotent_ddl(&bootstrap_snapshot(), d),
    }
}

/// Every credential registered to `user_id` — the allow-list the
/// authentication ceremony offers the authenticator.
///
/// # Errors
/// As the ORM fetch path ([`crate::sql::ExecError`]).
pub async fn for_user(pool: &Pool, user_id: i64) -> Result<Vec<WebauthnCredential>, ExecError> {
    use crate::sql::FetcherPool as _;
    WebauthnCredential::objects()
        .filter("user_id", user_id)
        .fetch(pool)
        .await
}

/// Delete the passkeys of `users`, in the transaction that deletes them.
#[cfg(all(feature = "admin", feature = "tenancy"))]
pub(crate) async fn delete_for_users_tx(
    tx: &mut PoolTx<'_>,
    users: &[i64],
) -> Result<u64, ExecError> {
    use crate::core::Column as _;
    let query = WebauthnCredential::objects()
        .where_(WebauthnCredential::user_id.is_in(users.to_vec()))
        .compile_delete()?;
    sql::delete_tx(&query, tx).await
}

/// Look a credential up by its (unique) base64url credential id — the
/// handle the authenticator returns at assertion time.
///
/// # Errors
/// As the ORM fetch path ([`crate::sql::ExecError`]).
pub async fn by_credential_id(
    pool: &Pool,
    credential_id: &str,
) -> Result<Option<WebauthnCredential>, ExecError> {
    use crate::sql::FetcherPool as _;
    Ok(WebauthnCredential::objects()
        .filter("credential_id", credential_id.to_owned())
        .fetch(pool)
        .await?
        .into_iter()
        .next())
}

/// Persist a freshly-registered credential. `public_key` is the
/// COSE-encoded key bytes; `sign_count` is the authenticator's initial
/// counter (often 0).
///
/// # Errors
/// As the ORM insert path ([`crate::sql::ExecError`]).
pub async fn register(
    pool: &Pool,
    user_id: i64,
    credential_id: &str,
    public_key: Vec<u8>,
    sign_count: i64,
    label: &str,
) -> Result<(), ExecError> {
    let mut row = WebauthnCredential {
        id: Auto::Unset,
        user_id,
        credential_id: credential_id.to_owned(),
        public_key,
        sign_count,
        label: label.to_owned(),
        created_at: Utc::now(),
    };
    row.insert(pool).await?;
    Ok(())
}

/// Delete one of `user_id`'s credentials, e.g. a lost or stolen key, and
/// end that user's sessions on `U` (the user model, with
/// `sessions_revoked_at`). `false`, sessions kept, when there is no such credential.
///
/// # Errors
/// As the ORM delete and update paths ([`crate::sql::ExecError`]).
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub async fn revoke<U: crate::core::Model + Send>(
    pool: &Pool,
    user_id: i64,
    credential_id: &str,
) -> Result<bool, ExecError> {
    let query = WebauthnCredential::objects()
        .filter("user_id", user_id)
        .filter("credential_id", credential_id.to_owned())
        .compile_delete()?;
    if crate::sql::delete_pool(&query, pool).await? == 0 {
        return Ok(false);
    }
    signed_cookie::revoke_sessions::<U>(pool, user_id, None, 0).await?;
    Ok(true)
}

/// Delete every credential `user_id` has and end their sessions on `U`;
/// returns how many credentials went.
///
/// # Errors
/// As the ORM delete and update paths ([`crate::sql::ExecError`]).
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub async fn revoke_all<U: crate::core::Model + Send>(
    pool: &Pool,
    user_id: i64,
) -> Result<u64, ExecError> {
    let n = WebauthnCredential::delete_where("user_id", user_id, pool).await?;
    signed_cookie::revoke_sessions::<U>(pool, user_id, None, 0).await?;
    Ok(n)
}

/// What [`update_sign_count`] did. Refuse the login unless
/// [`is_accepted`](Self::is_accepted).
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignCountUpdate {
    /// The stored counter moved up to the new value.
    Advanced,
    /// Both counters are 0: the authenticator keeps no counter.
    NoCounter,
    /// The stored counter is already at or above the new one: a clone,
    /// or a second assertion that lost the race.
    Stale,
    /// No credential has this id.
    Unknown,
}

impl SignCountUpdate {
    /// `true` for [`Advanced`](Self::Advanced) and [`NoCounter`](Self::NoCounter).
    #[must_use]
    pub fn is_accepted(self) -> bool {
        matches!(self, Self::Advanced | Self::NoCounter)
    }
}

/// Advance the stored signature counter after a successful assertion.
/// Writes only when `new_count` is above the stored count, so a racing
/// or cloned assertion can't move it back.
///
/// # Errors
/// As the ORM update path ([`crate::sql::ExecError`]).
pub async fn update_sign_count(
    pool: &Pool,
    credential_id: &str,
    new_count: i64,
) -> Result<SignCountUpdate, ExecError> {
    use crate::sql::UpdaterPool as _;
    if new_count > 0 {
        let moved = WebauthnCredential::objects()
            .filter("credential_id", credential_id.to_owned())
            .filter("sign_count__lt", new_count)
            .update()
            .set("sign_count", new_count)
            .execute(pool)
            .await?;
        if moved > 0 {
            return Ok(SignCountUpdate::Advanced);
        }
    }
    Ok(match by_credential_id(pool, credential_id).await? {
        None => SignCountUpdate::Unknown,
        Some(c) if c.sign_count == 0 && new_count == 0 => SignCountUpdate::NoCounter,
        Some(_) => SignCountUpdate::Stale,
    })
}
