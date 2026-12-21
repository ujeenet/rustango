# Admin staff

Admin staff lets people who are not superusers sign in to the admin, and each one sees only what their roles allow. Cargo feature: `admin-staff`; other names: admin roles, staff users, admin permissions, limited admin access.

## When to use

- Use it for the admin of an app with one database, when several people share it.
- Don't use it in a multi-tenant app: the tenant admin already uses each tenant's own roles, see [permissions](permissions.md).
- Don't make everybody a superuser instead: a superuser may do everything.

## Cargo feature

`admin-staff` (not in `batteries`).

## Example

```rust
use rustango::admin::access::ConsoleAccess;
use rustango::sql::Pool;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect("sqlite::memory:").await?;
    let secret = rustango::auth::signed_cookie::SessionSecret::from_bytes(vec![7; 32]);
    let _admin = rustango::admin::Builder::new(pool)
        .with_session_auth(secret)
        // Superusers, and everyone who holds `auth.access_admin`.
        .console_access(ConsoleAccess::AccessAdmin)
        .build();
    Ok(())
}
```

```bash
cargo run -- dbmigrate apply     # four new tables and the `staff` role
cargo run -- create-admin-role editors --perm auth.access_admin --perm posts.view --perm posts.change
cargo run -- create-admin alice --role editors
cargo run -- grant-admin-role bob editors
cargo run -- list-admin-roles --user bob
```

## Options

- `ConsoleAccess::SuperusersOnly` (default), `AccessAdmin`, `AnyActiveUser`.
- `.staff_tables(["invoice"])`: admin-only tables that staff may reach by codename.
- Codenames: `{table}.view`, `.add`, `.change`, `.delete`, and your own, such as `posts.publish`.

## Errors

- 403 names the missing codename. `GrantRefusal`: the user tried to give more than they hold.
- `AnyActiveUser` panics at `build()` on the production tier.

## Traps

- A role without `auth.access_admin` cannot sign in under `AccessAdmin`.
- A personal denial (`granted = false`) beats every role.
- `console_access` and `with_user_perms` both set who gets in: the later call wins.

## Full guide

[Staff access](https://github.com/ujeenet/rustango/blob/main/docs/admin.md#staff-access)
