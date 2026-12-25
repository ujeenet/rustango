# admin_demo — runnable companion to `docs/admin.md`

A focused showcase of the auto-admin. `Author`, `Tag`, `Post`, and `Comment`
models map onto Postgres; `Post` carries a rich `admin(...)` block, the server
registers two bulk **actions** (`publish` / `archive`), `Comment` is shown as a
read-only **inline** on the post page, and `Post` has an **audit trail**. The
app self-seeds (15 posts + comments) on first boot so the admin has data.

In-repo example → path dep on the framework. A real project uses
`rustango = "0.99"` from crates.io.

## What maps to which admin feature

| Where | Feature |
|---|---|
| `src/lib.rs` — `Post`'s `admin(...)` block | list_display, list_display_links, list_filter, search_fields, search_help_text, ordering, list_per_page, date_hierarchy, fieldsets, actions |
| `src/lib.rs` — `register_admin_inline!` | the comments inline on the post page |
| `src/lib.rs` — `audit(track = …)` | the audit-trail card on the post page |
| `src/lib.rs` — `admin_router` | the login (`with_session_auth`) and the `publish` / `archive` bulk actions |
| `tests/admin_smoke.rs` | asserts the login gate, then the list/detail render with filters + inline |

## Run it

```bash
docker compose -f ../getting_started_blog/docker-compose.yml up -d --wait postgres  # or any Postgres
docker compose -f ../getting_started_blog/docker-compose.yml exec postgres createdb -U rustango admin_demo
export DATABASE_URL=postgres://rustango:rustango@localhost:5432/admin_demo
export RUSTANGO_ENV=dev  # login cookies work without HTTPS
cargo run -- migrate     # create tables (+ the audit-log table)
cargo run -- create-admin alice --superuser  # the admin login
cargo run                # seeds on first boot; admin at http://localhost:8080/admin
cargo test               # integration test (needs DATABASE_URL)
```
