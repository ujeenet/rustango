# cookbook_blog — multi-tenant blog + feature cookbook

A living example that exercises every public feature surface in
`rustango` plus a chapter-by-chapter [COOKBOOK](COOKBOOK.md) keyed to
one minimal recipe and one verifying test per feature.

## Why

* **Reference**: every feature has a tested recipe.
* **Canary**: behaviour breakages surface in one place.
* **On-ramp**: read the cookbook top-to-bottom to learn rustango.

## Run

```sh
docker compose -f ../../../../docker-compose.yml up -d postgres
# The compose file creates only `rustango_test`; make this one once.
docker compose -f ../../../../docker-compose.yml exec postgres \
    createdb -U rustango cookbook_blog
DATABASE_URL=postgres://rustango:rustango@localhost:5432/cookbook_blog \
    cargo run -- migrate
# Create the `acme` tenant and a superuser (the password is printed once).
DATABASE_URL=postgres://rustango:rustango@localhost:5432/cookbook_blog \
    cargo run --bin cookbook_blog -- create-tenant acme
DATABASE_URL=postgres://rustango:rustango@localhost:5432/cookbook_blog \
    cargo run --bin cookbook_blog -- create-superuser acme root --generate
DATABASE_URL=postgres://rustango:rustango@localhost:5432/cookbook_blog \
    cargo run --bin cookbook_blog
```

Only tenant hosts serve pages; the apex `http://localhost:8080/` answers 404.
Visit:

* `http://acme.localhost:8080/admin`        auto-admin (log in as `root`)
* `http://acme.localhost:8080/api/authors`  JSON API

## Test

Tests run against the docker postgres started above:

```sh
DATABASE_URL=postgres://rustango:rustango@localhost:5432/cookbook_blog \
    cargo test
```

Test files mirror the cookbook chapters (`tests/cookbook_chapter01_*.rs`
… `tests/cookbook_chapter21_*.rs`) — 30 files across 21 chapters, since
some chapters split into more than one.
