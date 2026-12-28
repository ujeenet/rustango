# Admin

The admin is a ready web back office: it finds every model and gives you list, search, create, edit and delete pages. Cargo feature: `admin`; other names: admin panel, back office, dashboard, CRUD UI.

## When to use

- Use it for staff who look at and change data.
- Don't use it as the public site: use [HTML views](html-views.md).
- To let in people who are not superusers see [admin staff](admin-staff.md). To add a page see [admin pages](admin-pages.md).

## Cargo feature

`admin` (in `batteries`); `admin-sso` adds login with an identity provider.

## Example

```rust
use rustango::prelude::*;
use rustango::sql::Pool;

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "posts",
    display = "title",
    admin(list_display = "id, title", search_fields = "title", list_per_page = 25)
)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect("sqlite::memory:").await?;
    // In an app: SessionSecret::from_env_or_random()
    let secret = rustango::auth::signed_cookie::SessionSecret::from_bytes(vec![7; 32]);
    let admin = rustango::admin::Builder::new(pool)
        .title("My shop")
        .admin_prefix("/admin") // the same path as `nest` below
        .with_session_auth(secret)
        .build();
    let _app: axum::Router = axum::Router::new().nest("/admin", admin);
    Ok(())
}
```

Make the first login: `cargo run -- create-admin alice --superuser`.

## Options

- On the model, `admin(..)`: `list_display`, `search_fields`, `list_filter`, `ordering`, `readonly_fields`, `list_per_page`.
- On the builder: `.secure_cookies(true)` (the default unless `RUSTANGO_ENV` is `dev` or `test`), `.primary_color("#2c6fb0")`, `.theme_mode("auto")`, `.from_settings(pool, &settings)`.
- In `[admin]`: `session_timeout_minutes = 30` signs quiet users out; `docs_link = "/handbook"` (or `false`) changes the sidebar's Docs link.
- Users sort the list by clicking a header (`?sort=title`, `?sort=-title`); `ordering` is the start order. Only listed columns sort, never a computed or secret one.
- A foreign key is a `<select>` of target rows by their `display` field; over 100 rows it is a search input, so give the target `search_fields`. `raw_id_fields` and `autocomplete_fields` choose another input.
- `#[rustango(access = "own_pages")]`: no standard pages for this table.

## Errors

- 403 names the missing codename, such as `posts.change`.

## Traps

- Without `with_session_auth` (or your own login in front) the admin is open to everyone.
- `admin_prefix` must be the same path as `nest`, or every link is a 404.
- A model in a library crate that nothing uses can be missing: the linker drops it. Mention the type once in `main`.
- Under tenancy each tenant has its own admin with its own users; `Cli::tenancy()` mounts it.
- Secrets in a column: add `formfield_overrides = "api_key: password"`, or the page shows them.

## Full guide

[Admin](https://github.com/ujeenet/rustango/blob/main/docs/admin.md)
