# Two-factor login and passkeys

This adds a second proof to a login: the 6-digit code of an authenticator app (TOTP), or a passkey (WebAuthn). Cargo features: `totp` and `passkey`; other names: 2FA, MFA, one-time password, Google Authenticator, FIDO2, biometric login.

## When to use

- TOTP: a second step after the password.
- Passkey: login with a fingerprint, face or security key.
- The admin and the tenant login have TOTP built in: turn on `totp` and don't write it again.

## Cargo feature

`totp` (in `batteries`), `passkey` (not in `batteries`).

## Example

```rust
use rustango::auth::totp::{matched_step, otpauth_url, TotpConfig, TotpSecret};

/// Step 1: the user turns it on. Store the secret, show the URL as a QR code.
fn enroll(email: &str) -> (String, String) {
    let secret = TotpSecret::generate();
    let url = otpauth_url("My shop", email, &secret, TotpConfig::default());
    (secret.to_base32(), url)
}

/// Step 2: at login. Store the returned step: a code works only once.
fn check(stored: &str, code: &str, last_step: Option<u64>) -> Option<u64> {
    let secret = TotpSecret::from_base32(stored)?;
    let step = matched_step(&secret, code, TotpConfig::default())?;
    (Some(step) > last_step).then_some(step)
}

fn main() {
    let (secret, url) = enroll("ada@example.com");
    assert!(url.starts_with("otpauth://totp/"));
    assert_eq!(check(&secret, "not a code", None), None);
}
```

Passkeys: `rustango::auth::passkey` has `RegistrationOptions` and `AuthenticationOptions` for the browser, and `verify_registration` and `verify_authentication` for its answer.

## Options

- `TotpConfig::default()`: a new code every 30 seconds, 6 digits, one step of clock difference.
- Passkeys ask for a PIN or a fingerprint; `.user_verification(UserVerification::Preferred)` makes that optional.
- A lost phone: `manage reset-admin-totp <username>`, `reset-user-totp <tenant> <username>`.

## Errors

- `PasskeyError::UserNotVerified`: the key was touched, but no PIN or fingerprint was given.
- The JWT login answers 401 `totp_required` when the code is missing.

## Traps

- `verify` accepts a code twice within its time. `matched_step` with a stored step does not.
- Keep the secret encrypted in the database, see [secrets](secrets.md).
- Recovery codes are not built in.
- Keep the passkey challenge on the server between the two steps: `seal_challenge`, `open_challenge`.

## Full guide

[Two-factor auth](https://github.com/ujeenet/rustango/blob/main/docs/security.md#adding-two-factor-auth-totp)
