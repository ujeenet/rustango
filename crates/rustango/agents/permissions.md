# Permissions and roles

This decides who may do what: users get roles, roles hold *codenames* such as `posts.change`, and routes ask for a codename. Cargo feature: `tenancy` (it also works in an app with one tenant); other names: RBAC, authorization, access control, groups, policies, route guards.

## When to use

- Use it for users of the tenancy layer, for [ViewSets](viewsets.md) and [HTML views](html-views.md).
- For the admin of an app with one database use [admin staff](admin-staff.md).
- Don't check `is_superuser` in each handler: put the rule on the route.

## Cargo feature

`tenancy` (not in `batteries`).

## Example

```rust
use std::sync::Arc;

use axum::routing::get;
use axum::Router;
use rustango::auth::permissions::{assign_role, create_role, grant_role_perm, Grantor, UserId};
use rustango::auth::CurrentUser;
use rustango::sql::Pool;
use rustango::tenancy::auth_backends::{ApiKeyBackend, AuthBackend, ModelBackend};
use rustango::tenancy::{RouterAuthExt, TenancyError};

async fn me(CurrentUser(user): CurrentUser) -> String {
    user.map(|u| u.username().to_owned()).unwrap_or_default()
}

pub fn app() -> Router {
    let backends: Vec<Arc<dyn AuthBackend>> =
        vec![Arc::new(ModelBackend), Arc::new(ApiKeyBackend)];
    let editors = Router::new()
        .route("/drafts", get(|| async { "drafts" }))
        .require_perm("posts.change"); // inner: the right
    Router::new()
        .route("/me", get(me))
        .merge(editors)
        .require_auth(backends) // outer: the login
}

pub async fn make_editor(user: i64, pool: &Pool) -> Result<(), TenancyError> {
    let editor = create_role("editor", "", pool).await?;
    grant_role_perm(Grantor::System, editor, "posts.change", pool).await?;
    assign_role(Grantor::System, UserId::new(user), editor, pool).await
}
```

## Options

- `require_any_perm(&[..])`, `require_all_perm(&[..])`, `optional_auth(..)`; in a handler the `CallerPerms` extractor.
- `Grantor::User(id)`: checks that this user may give the right. `Grantor::System`: your own code.
- Roles in your own tables: implement `PermissionSource`, then `Cli::with_grant_source(GrantSource::replace(..))` or `alongside`.
- Commands: `create-role`, `grant-perm`, `assign-role`.

## Errors

- 401: nobody is signed in. 403: signed in, but without the codename.
- `TenancyError::GrantRefused`: you tried to give more than you hold.

## Traps

- `require_perm` goes inside, `require_auth` outside. The other order answers 401 to everyone.
- `CurrentUser` never fails: without `require_auth` it is just `None`.
- Both need a tenant in the request; without the tenancy layer you get a 500.
- A personal "no" beats every role. A superuser passes everything.
- Codenames use the table name: `posts.change`, not `post.change`, for the table `posts`.

## Full guide

[Auth backends and permissions](https://github.com/ujeenet/rustango/blob/main/docs/auth-backends.md)
