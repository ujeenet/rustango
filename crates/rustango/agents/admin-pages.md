# Custom admin pages

A custom admin page is your own handler inside the admin, with the same sidebar, login and look. Cargo feature: `admin`; other names: custom admin view, admin action, admin dashboard page, `AdminViewCtx`, `register_admin_view`.

## When to use

- Use it for a report, or for a button that does one job on a model.
- Don't copy the admin's HTML: `ctx.render` draws the frame for you.
- For an action on rows ticked in the list, use a bulk action (`Builder::register_action`, see the guide).

## Cargo feature

`admin` (in `batteries`).

## Example

```rust
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use rustango::admin::{AdminHtml, AdminPage, AdminViewCtx};
use rustango::sql::Pool;

async fn stats(_pool: Pool, req: Request<Body>) -> Response {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return StatusCode::FORBIDDEN.into_response(); // not an admin request
    };
    let mut body = AdminHtml::text("42 posts"); // `text` escapes
    if ctx.holds("posts", "publish") {
        body = body
            .push(AdminHtml::trusted("<form method=\"post\">"))
            .push(ctx.csrf_input())
            .push(AdminHtml::trusted("<button>Publish</button></form>"));
    }
    ctx.render(AdminPage::new("Post statistics", body))
}

// table, path, method, label, handler: /admin/posts/stats
rustango::register_admin_view!("posts", "stats", Method::GET, "Statistics", stats);

fn main() {}
```

## Options

- `perm = "publish"` as the last argument asks for `posts.publish`. Without it a GET needs `posts.view`, a write `posts.change`.
- `AdminPage`: `with_subtitle`, `with_crumbs`, `with_status`.
- `ctx`: `url(path)`, `holds(table, codename)`, `read_only(table)`, `reads_audit()`, `csrf_input()`, `csp_nonce()`, `is_tenant_admin()` (`tenancy`).

## Errors

- `from_extensions` gives `None` outside the admin.

## Traps

- `AdminHtml::trusted` does not escape. Use `text` for every value from a user or the database.
- Hiding a button protects nothing: check `ctx.holds` again in the handler that does the work.
- Paths like `new`, `{pk}/edit` and `{pk}/delete` belong to the admin; a view there is skipped with a warning, unless the model has `access = "own_pages"`.

## Full guide

[A custom page inside the admin frame](https://github.com/ujeenet/rustango/blob/main/docs/admin.md#a-custom-page-inside-the-admin-frame)
