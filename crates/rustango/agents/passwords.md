# Passwords

This hashes, checks and rates passwords with argon2id, the current safe choice. Cargo feature: `passwords`; other names: password hashing, bcrypt replacement, argon2, login check, sign-up.

## When to use

- Use it when you store passwords in your own user table.
- Don't use it for users of the tenancy layer or the admin: they already do it.
- Don't store a password, not even encrypted, and don't use SHA-256 for it.

## Cargo feature

`passwords` (in `batteries`).

## Example

```rust
use rustango::auth::passwords::{hash_async, strength_score, verify_async, verify_dummy_async};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Sign-up: store this text in a column of 255 characters.
    assert!(strength_score("CorrectHorseBatteryStaple!42").is_empty());
    let stored = hash_async("CorrectHorseBatteryStaple!42").await?;

    // Login.
    assert!(verify_async("CorrectHorseBatteryStaple!42", &stored).await?);
    assert!(!verify_async("wrong", &stored).await?);

    // No such user? Spend the same time, so nobody can find out who has an account.
    verify_dummy_async("wrong").await?;
    Ok(())
}
```

After the check, start a [session](sessions.md) or make a [JWT](jwt.md).

## Options

- `[auth] argon2_memory_kib`, `argon2_iterations`, `argon2_parallelism`; default 19456, 2, 1.
- `needs_rehash(&stored)` and `rehash_async(attempt, &stored)`: move old hashes to today's cost after a login.
- `[auth] hash_wait_ms` (5000): how long a check waits for a free slot.

## Errors

- `PasswordError::Busy`: too many checks at once. Answer 503.

## Traps

- `hash` and `verify` without `_async` block a server thread. Use the async forms in handlers.
- `strength_score` gives hints; an empty list means "good enough". Refuse on the issues you care about.
- The same answer for "no such user" and "wrong password", always.
- Limit the login route too, see [middleware](middleware.md).

## Full guide

[Passwords](https://github.com/ujeenet/rustango/blob/main/docs/auth-passwords.md)
