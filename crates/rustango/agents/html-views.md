# HTML views

HTML views serve list, detail, create, edit and delete pages for a model from your Tera templates. Cargo feature: `template_views`; other names: templates, server-side rendering, generic views, `ListView`, pages, forms.

## When to use

- Use them for pages that people read in a browser.
- Don't use them for JSON: use a [ViewSet](viewsets.md). For an internal back office use the [admin](admin.md): it needs no templates.

## Cargo feature

`template_views` (in `batteries`). Permission checks also need `tenancy`.

## Example

```rust
use std::sync::Arc;

use rustango::core::Model as _;
use rustango::prelude::*;
use rustango::sql::Pool;
use rustango::templates::extensions::html_tera;
use rustango::templates::views::ListView;
use rustango::testkit::client::TestClient;

#[derive(Model, Debug, Clone)]
#[rustango(table = "posts")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub title: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect("sqlite::memory:").await?;
    rustango::testkit::create_tables_for::<Post>(&pool).await?;
    Post { id: Auto::Unset, title: "<b>".into() }.save(&pool).await?;

    // In an app: html_tera_from_glob("templates/**/*")?
    let mut tera = html_tera();
    let page = "{% for p in object_list %}{{ p.title }}{% endfor %}";
    tera.add_raw_template("posts_list.html", page)?;

    let app = ListView::for_model(Post::SCHEMA)
        .page_size(20)
        .order_by("id", true) // true = newest first
        .allow_anonymous()
        .router("/posts", Arc::new(tera), pool);
    let html = TestClient::new(app).get("/posts").send().await;
    assert_eq!(html.text(), "&lt;b&gt;"); // values are escaped
    Ok(())
}
```

## Options

- `cargo run -- make:views Post` writes the five pages of a model, with templates and a login in front of the forms.
- Views: `ListView`, `DetailView`, `CreateView::for_model(SCHEMA, &["title"])`, `UpdateView`, `DeleteView`, also `TemplateView` and `RedirectView`.
- Templates: `<table>_list.html`, `<table>_detail.html`, `<table>_form.html`, `<table>_confirm_delete.html`, or `.template("x.html")`.
- `.filter_fields(..)`, `.search_fields(..)`, `.success_url("/posts")` (a named URL works too), `.validator(..)`, `.permissions_for_model()` with `.tenant_router(prefix, tera)`.

## Errors

- A failed form comes back as 422 with `form.errors.<field>` and `form.errors.__all__`.

## Traps

- A view panics when mounted until you call `allow_anonymous()`, `login_required()`, `permissions(..)` or `permissions_for_model()`.
- Every form needs `{{ csrf_input | safe }}`, and the CSRF layer must be on (`Cli::with_csrf()`).
- A field in the `CreateView` list is user input. Set `author_id` in your own handler instead.
- Build Tera with `html_tera`: it escapes every template.

## Full guide

[HTML views](https://github.com/ujeenet/rustango/blob/main/docs/html-views.md)
