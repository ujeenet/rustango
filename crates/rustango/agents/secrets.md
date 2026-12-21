# Secrets and Azure login

This reads passwords and keys from a safe place, encrypts single database columns, and gets access tokens from Azure without a stored password. Cargo features: `secrets`, `casts` for encrypted columns, `azure-identity`; other names: vault, key management, encryption at rest, managed identity, workload identity.

## When to use

- `secrets`: your code needs an API key or a password.
- `casts`: a column must not be readable in the database or in a backup.
- `azure-identity`: the app runs in Azure and calls an Azure service.
- For passwords of people use [passwords](passwords.md): those are hashed, not encrypted.

## Cargo feature

`secrets`, `casts` (in `batteries`), `azure-identity` (turned on by `storage-azure`).

## Example

```rust
use std::sync::Arc;

use rustango::azure::{AzureCredential, AzureIdentity};
use rustango::crypto::secrets::{BoxedSecrets, EnvSecrets, InMemorySecrets};

/// A token for one Azure service. It is kept and renewed for you.
async fn vault_header() -> Result<String, Box<dyn std::error::Error>> {
    let azure = AzureCredential::new(AzureIdentity::from_env()?)?;
    let token = azure.token("https://vault.azure.net/.default").await?;
    Ok(format!("Bearer {}", token.secret()))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Reads MYAPP_STRIPE_KEY from the environment.
    let _live: BoxedSecrets = Arc::new(EnvSecrets::with_prefix("MYAPP_"));
    // In tests:
    let secrets: BoxedSecrets = Arc::new(InMemorySecrets::new().with(&[("STRIPE_KEY", "x")]));
    assert_eq!(secrets.require("STRIPE_KEY").await?, "x");
    assert_eq!(secrets.get("NOT_SET").await?, None);
    let _ = vault_header;
    Ok(())
}
```

An encrypted column: `#[rustango(secret)] pub token: Cast<EncryptedString>` from `rustango::orm::casts`, with `RUSTANGO_SECRET_KEY` set (32 bytes or more).

## Options

- Another vault: implement the trait `Secrets`, it has one method, `get`.
- Any setting from the environment: `RUSTANGO__MAIL__SMTP_PASSWORD` sets `[mail] smtp_password`.
- `AzureIdentity`: `managed_identity()`, `user_assigned(id)`, `workload_identity_from_env()`, `client_secret(..)`.
- New key: `RUSTANGO_SECRET_KEY_PREVIOUS` keeps the old one readable.

## Errors

- `SecretsError`: `NotFound`, `Invalid`, `Denied`, `Unavailable` (try later), `Backend`.
- `AzureAuthError`: `NotConfigured`, `Rejected`, `Unavailable`.

## Traps

- `config/*.toml` is in git. No secret goes there.
- You cannot filter on an encrypted column: the same text looks different each time.
- After a 401 from Azure call `azure.refused(scope, &token).await`, then ask for a token again.
- Lose `RUSTANGO_SECRET_KEY`, and the encrypted data is lost.

## Full guide

[Managing secrets](https://github.com/ujeenet/rustango/blob/main/docs/security.md#managing-secrets) · [Azure login](https://github.com/ujeenet/rustango/blob/main/docs/files.md#signing-in-to-azure-azurecredential)
