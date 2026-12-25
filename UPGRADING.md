# Upgrading rustango

For application developers moving an app between rustango versions.
Maintainers cutting a release want [RELEASING.md](RELEASING.md) instead.

rustango is `0.x`. Every minor bump is allowed to break something, and
several have. What follows is a method that survives that, and then the
per-version notes.

The method came out of a real 0.52.1 → 0.57.6 upgrade of a production
app. That upgrade needed **one line** of application code — not because
the range was gentle (it carries six breaking changes) but because none
of them touched API that app used. The work was establishing that, and
the establishing is the reusable part.

---

## The flow

1. **Find out whether the target is published.**

   ```bash
   curl -s https://crates.io/api/v1/crates/rustango/versions \
     | python3 -c 'import json,sys; print(json.load(sys.stdin)["versions"][0]["num"])'
   ```

   If the version is absent it is a git pin, and you need a commit:

   ```bash
   git -C …/rustango rev-parse origin/release/vX.Y.Z
   ```

   Pin a **rev**, not a branch. A release branch can be force-pushed
   while its PR is open, and a `branch = …` dependency would silently
   rebuild against different code. Every entry for the package —
   including `[dev-dependencies]`, which is where `testkit` usually goes
   — carries the same rev; cargo requires one source per package.

   When the version is published, both entries go back to
   `version = "X.Y.Z"` and the `git`/`rev` keys come out.

2. **Check your feature list still exists.** A renamed or removed
   feature fails to resolve with a message that never names the version
   boundary, so check before you build: pull
   `crates/rustango/Cargo.toml` at the target ref and diff the
   `[features]` keys against the ones you ask for.

3. **Read [CHANGELOG.md](CHANGELOG.md) across the whole range**, not
   just the target. Do not grep for "breaking" alone — the phrasing that
   matters is also "you must", "no longer", and "can stop a working app
   booting".

4. **For each breaking change, grep your tree for the API it names, and
   write the verdict down.** "Not used — 0 references" is a finding and
   deserves recording; next time you will not have to re-derive it.

5. **Build, clippy, test — in that order**, because the first two are
   fast. Run the suite with the feature set production runs, not the
   default one. `--no-default-features --features sqlite` and
   `--all-features` can disagree.

6. **Boot it.** A framework upgrade can compile and still refuse to
   start — the session-secret rule below does exactly that. Run
   `migrate` (engine v2: `dbmigrate apply`), then `runserver`, and *read
   the log* rather than only the exit code. Warnings here are the point.

7. **Engine v1: look for a generated system migration.** `migrate`
   writes one when the framework's own tables change. It is untracked
   until you commit it, nothing prompts you, and it has to reach
   production. See below. Engine v2 ships the framework's tables inside
   rustango and writes no such file.

8. **Check the production environment against the new rules _before_
   deploying**, not after.

---

## Things that bite regardless of version

### The session secret can stop a running app booting

Every reader of `RUSTANGO_SESSION_SECRET` goes through
`SessionSecret::from_b64`, which requires **valid base64 decoding to ≥32
bytes**. A passphrase or a hex string used to sign fine and now fails at
startup. Note that a 32-*character* base64 string is only 24 bytes.

Check the target box without printing the secret:

```bash
ssh <host> 'systemctl show <unit> -p Environment' \
  | tr ' ' '\n' | grep -o 'RUSTANGO_SESSION_SECRET=.*' | cut -d= -f2- \
  | python3 -c 'import base64,sys; v=sys.stdin.read().strip().strip("\"");
raw=base64.b64decode(v, validate=True); print(len(v), "chars ->", len(raw), "bytes")'
```

You want `44 chars -> 32 bytes`. If it raises, or the count is under 32,
regenerate with `openssl rand -base64 32` **before** deploying —
rotating the secret signs everyone out, so do that deliberately rather
than discovering it as a boot failure.

`SessionSecret::from_bytes` enforces the same floor and **panics** below
it. That only affects apps constructing a secret from a custom source
(Vault, KMS, a secrets manager); apps that only *consume*
`ctx.session_secret` are unaffected.

### A generated system migration has to reach production

Engine v1 only. After a switch to engine v2 this folder is unused; see
"What is left over" under 0.71.0.

`migrate` generates and applies a **system** chain in
`system/migrations/` (ledger `__rustango_system_migrations__`) owning
every `rustango_*` table. When a release adds framework tables, the
first `migrate` on the new version emits a new file there.

Two consequences:

1. **Commit the generated file.** Otherwise the repo and the running
   registry disagree about what the chain is.
2. **Make sure `system/` is in your deploy.** A deploy that rsyncs
   `templates/ migrations/ config/ locales/ assets/` does *not* carry
   `system/`. Either add it — deterministic, and production applies the
   same file development did — or let `migrate` regenerate it on the
   box. Regeneration works, but then production writes its own copy of a
   file the repo also has, and the two agree only for as long as
   generation stays deterministic.

Your tenant-scoped chain under `migrations/` is unaffected by framework
upgrades.

### Open a pool after applying settings, not before

0.57.x warns when a pool is constructed before `[database]` settings are
applied, because such a pool silently runs on environment defaults:

```
1 database pool(s) were opened before settings were applied and are running on
environment defaults — move `.with_settings(…)` ahead of any pool construction
```

If a pool is built early — a translation-overrides pool, a health probe
— install the tuning before it:

```rust
if let Ok(s) = rustango::config::Settings::load_from_env() {
    let _ = rustango::sql::configure_pools(s.database.pool_tuning());
}
```

`configure_pools` is first-call-wins, so the builder's own later call is
a no-op for tuning and everything else `with_settings` does is
untouched.

---

## Unreleased

- **`rustango-telemetry` 0.2 has no wrappers.** Only for apps that use 0.1. Remove `traced_queue`, `traced_cache`, `traced_storage`, `traced_mailer`, `trace_logins()` and the crate's features `jobs`, `cache`, `storage`, `email` and `login`. Handlers take `Extension<Arc<DatabaseJobQueue>>` again. For a cache, disk or mailer you build yourself use `rustango::cache::observed`, `storage::observed` or `email::observed`. The table is in [the telemetry guide](docs/telemetry.md#coming-from-version-01).

  Jobs that wait during the deploy still have the old key `_trace` inside. Most jobs ignore it: nothing to do. A job with `deny_unknown_fields` or `#[serde(flatten)]`, or one that is an enum or a map, does not. For those:

  1. On 0.1, deploy `traced_queue(queue).without_key()` everywhere.
  2. Wait until all older jobs are gone, also delayed and failed ones.
  3. Upgrade. From then on one deploy is enough, forwards and back.

  Two more things change. A job queue that is not rustango's has no spans any more: put `rustango_telemetry::task` around the work in its worker. And cache calls count against `max_queries` together with the queries, 200 for one request: raise it with `Setup::max_queries` if a page now says that spans are missing.

  There is no migration, unless your `rustango_jobs` table is older than 0.60.1 and has no `context` column.

## 0.99.1

Nothing in your code changes. Run your migrations as usual: `dbmigrate apply` (engine v1: `migrate`).

- **Are you on engine v2 with tenants, and coming from a version before 0.96?** Skip 0.99.0 and go to 0.99.1: `dbmigrate apply` failed there with a missing column, `login_generation`.
- **Did 0.99.0 refuse a SQLite or MySQL tenant because it "is configured for backend `postgres`"?** Migrate again. The row is corrected from the tenant's own database URL.

## 0.99.0

- A runtime table's REST API (`DynAccess::Codenames`) lets a caller set a link only when they hold `{target}.view`. Give your writers that codename; sending back the stored value still works.
- `rustango-dynmodels` has two more tables, `dyn_upload` and `dyn_refresh`. Run `manage dynmodels sync`, then `manage dbmigrate apply` (on MariaDB `makemigrations`, then `migrate`). Its feature `console` now also turns on `jobs-postgres` and `uploads` of rustango.
- **`funcs::length` counts characters on MySQL and MariaDB.** It wrote `LENGTH(x)` there, which counts bytes, so `é` was 2. Now it writes `CHAR_LENGTH(x)`, as PostgreSQL and SQLite always counted. Do you need the bytes? Read the text and use `str::len`. A MySQL index on the expression `LENGTH(x)` no longer helps such a filter: make it over `CHAR_LENGTH(x)`. Numbers you stored with `length` keep the old count until you write them again.
- **`trunc_year`, `trunc_month`, `trunc_day` and `trunc_date` are gone: use `bucket`.** It gives a real date (`chrono::NaiveDate`) on every database. PostgreSQL gave a timestamp before, and MySQL and SQLite gave text, so a column you store it in should now be a `DATE`. `trunc_with_tz` stays.

  | Before | After |
  |---|---|
  | `trunc_year(F("at"))` | `bucket(F("at"), DateKind::Year)` |
  | `trunc_month(F("at"))` | `bucket(F("at"), DateKind::Month)` |
  | `trunc_day(F("at"))`, `trunc_date(F("at"))` | `bucket(F("at"), DateKind::Day)` |

  Import `rustango::core::funcs::bucket` and `rustango::core::DateKind`. Where an `Expr` is expected exactly, add `.into()`. `bucket` refuses a source that is not a known date or time: wrap it in `cast(…, FieldType::DateTime)`. The `ScalarFn` variants `TruncYear`, `TruncMonth` and `TruncDay` are gone too.
- **`AggregateExpr` has one form for a total.** `AggregateExpr::Sum("price")`, `Count(None)` and the others still build one, so most code does not change. They are functions now, so a `match` or `matches!` on them does not compile: match `AggregateExpr::Agg { func: AggFunc::Sum, arg, .. }`, or `CountAll` for `COUNT(*)`; or compare with `==`.
- **`AggregateQuery::group_by_exprs` holds `GroupExpr`.** Only for code that builds the query by hand: wrap each expression in `GroupExpr::hidden(expr)`, or `GroupExpr::named("key", expr)` to return its value.
- **SQLite: `avg` of a `Decimal` reads as `SqlValue::F64`**, as on PostgreSQL and MySQL. It was a `SqlValue::Decimal`, only in the rows of `.fetch()`.
- **MySQL: `/` between two integers is a whole number in more places**, as on the other databases: also when one side is a `cast` to an integer, `length` or `extract_*`. Use `decimal_div` for the fraction.
- **An admin save writes only the changed fields.** An `AdminDerivedField` hook gets only those in `values`, on the main form too: read the others from `before`. A save with no change sends no `admin_pre_save` or `admin_post_save` and runs no hook, also when only inline rows changed; those send their own signals. A form posted without the hidden `shown-<field>` inputs, such as from a script or your own `form.html` that does not print `input`, is written as before.
- **Reset passwords that were typed in an admin inline row.** This matters only if you registered an inline whose child is a user table with a password field, such as a custom user model. Such a row stored the password as typed, so that user could not sign in: set a new password on the user's own page, and replace the old one wherever else it is used. The audit log never held it.
- **OpenAPI request bodies no longer show the parent key of a nested ViewSet or the owner column of `OwnedBy`.** The server sets both, so a client generated again loses that property; drop it from your calls. With `OwnedBy::superuser_sees_all` it still shows. To hide the pins of your own `ViewSetFilter`, implement `pinned_fields`.
- **`ModelForm::for_update` fails on a row that is gone.** `save` and `commit` return `ModelFormError::Database(e)` with `e.is_not_found()`, for example when another user deleted the row. Answer that with a `404`; before, they returned `Ok`.
- **A text array in a JSON body takes only strings.** `{"tags": ["a", null]}` and `{"tags": [5]}` are now a `400`; before, they stored `"null"` and `"5"`. Leave the `null` out, or send `"5"`. This is PostgreSQL only, and rows saved before keep their value.
- **MySQL and MariaDB: queue names match exactly.** If the app dispatches on `.queue_name("Reports")` but its workers run `.queue_name("reports")`, the jobs now wait: before, the database ignored case and accents. Use the same spelling on both sides. Upper-case names are fine.
- **A sealed job's error is withheld in its job and dead rows too.** `last_error` and `rustango_jobs_failed.error` now hold only its length and hash, as the history did, so the Jobs page no longer shows text that can quote the payload. `on_dead_letter` still gets the full text; set `HISTORY_ERRORS = true` on the job to keep it stored.
- **A failed job insert is `JobError::Store`.** `enqueue`, `dispatch` and `cancel` on a database or tenant queue return `JobError::Store` when the database fails. If you matched `JobError::Queue` for that, match `Store` now. `Queue` now means only a job the queue refused, such as one without a handler, or an id it did not give out.
- **Two ViewSet setups no longer mount.** A `cursor_pagination` on a column (or primary key) the list serializer guards with `requires_perm`: page on a column every caller sees. A `many(writable)` over a `through = "table"` model with a soft delete or global scopes: drop those from the link model, or serve it with its own ViewSet.
- **Separate database variables win over `DATABASE_URL`.** This matters only if you set both. Read this before you migrate, because it decides which database is changed.

  | You set | Before | After |
  |---|---|---|
  | only `DATABASE_URL`, or only `DB_*` | that one | that one |
  | `DATABASE_URL`, and `DB_HOST` + `DB_USER` + `DB_NAME` | `DATABASE_URL` | `DB_*` |
  | `DATABASE_URL`, and only some of the three | `DATABASE_URL` | `DATABASE_URL` |
  | a MySQL or SQLite `DATABASE_URL`, and the three without `DB_DRIVER` | `DATABASE_URL` | `DATABASE_URL` |
  | `DATABASE_URL`, `DB_DRIVER=sqlite` and `DB_NAME` | `DATABASE_URL` | the SQLite file |
  | a `DATABASE_URL` with a password, and the three without `DB_PASSWORD` or `DB_PASSWORD_FILE` | `DATABASE_URL` | `DATABASE_URL` |
  | a `DATABASE_URL` that requires TLS (`sslmode=require` or stricter, a certificate), and the three without TLS in `DB_PARAMS` | `DATABASE_URL` | `DATABASE_URL` |
  | `DATABASE_URL` in the shell, and `DB_*` in `.env`, read by `load_dotenv()` | `DATABASE_URL` | `DATABASE_URL` |

  Some hosting platforms set both for you. Look at your server's variables, then ask the new version before you migrate:

  ```sh
  myapp check --deploy   # warns when both are set, and names the one in use
  myapp db:info          # shows the host and the database
  ```

  To keep the old address, remove the `DB_*` variables:

  ```sh
  # before: the app used "shop"
  DATABASE_URL=postgres://app:pw@db1/shop
  DB_HOST=db2
  DB_USER=app
  DB_NAME=other
  # after: the same variables mean "other" on db2. For "shop", keep only this:
  DATABASE_URL=postgres://app:pw@db1/shop
  ```

  A complete set with a mistake in it, such as a port that is no number or a password file that cannot be read, stops the start. It does not fall back to `DATABASE_URL`. The environment still wins over `[database]` in the settings files.
- **Load `.env` with `rustango::env::load_dotenv()`.** Rustango then knows which values come from the file, so `DATABASE_URL=… myapp migrate` wins over `DB_*` in `.env`. With the old line it does not: a complete `DB_*` set in the file wins.

  ```rust
  // before
  let _ = dotenvy::dotenv();
  // after; the `dotenvy` line in Cargo.toml can go
  rustango::env::load_dotenv();
  ```
- **SQLite with `DB_DRIVER=sqlite`: `DB_NAME` is the plain path.** A `?`, `%` or `#` in it is part of the file name. Move options out:

  ```sh
  # before
  DB_NAME=app.db?mode=rwc
  # after
  DB_NAME=app.db
  DB_PARAMS=mode=rwc
  ```
- **`DB_HOST` holds a host name only.** A value with a port or a login in it is an error. Use `DB_PORT` and `DB_USER`.
- **Rust code that uses `rustango::env::DbDriver`:**

  ```rust
  // before
  let port: u16 = DbDriver::Postgres.default_port();
  // after: SQLite has no port
  let port: Option<u16> = DbDriver::Postgres.default_port();
  ```

  A `match` on `DbDriver` meets the new `Sqlite` in its `_` arm.
- **Browsers get HTML error pages by default.** Before, an app without `[errors] enabled = true` answered an unknown page with JSON or plain text, also in a browser. This needs the `template_views` feature.

  | Who asks | Before | After |
  |---|---|---|
  | A browser that opens a page or sends a form | JSON, text or an empty body | a styled page, never stored in a cache |
  | `fetch`, htmx, API clients, `HEAD`, images | as the app sent it | the same |
  | A browser, and one of the generated views (`DetailView` and the others), the admin, the console or a `*_or_403` gate refused | JSON | a styled page with the same status |
  | A browser, and your own handler returned JSON without a `Message`, such as a plain `ApiError` | that JSON | the same |
  | A browser, and the app sent its own HTML error page | that page | the same |

  The status stays the same. If `templates/errors/404.html` exists it is used. If you set `enabled = true`, nothing changes. To turn the pages off:

  ```toml
  [errors]
  enabled = false
  ```

  ```rust
  // the same in code, on server::Builder, AppBuilder and Cli
  .error_pages(None)
  ```

  A test that sends `Accept: text/html` and reads a JSON error must ask with `Accept: application/json`, or turn the pages off.

  `ErrorPagesLayer::from_settings` now returns a layer when `enabled` is not set. Give it to `.error_pages(..)` as it is:

  ```rust
  // before
  if let Some(layer) = ErrorPagesLayer::from_settings(&s) { builder = builder.error_pages(layer); }
  // after (the old code would leave the default on when the setting is `false`)
  builder = builder.error_pages(ErrorPagesLayer::from_settings(&s));
  ```
- **Some API errors have another status or code.** Look for clients and tests that check the old one:

  | What happened | Before | After |
  |---|---|---|
  | `RustangoError` from a database call: no row | 500 | 404 `not_found` |
  | the same: a unique value is taken | 500 | 409 `conflict` |
  | the same: deadlock, lock timeout, no free connection | 500 | 503 with `Retry-After` |
  | A ViewSet write on PostgreSQL whose lock wait ran out, or a missed `NOWAIT` lock on PostgreSQL or MySQL | 400 | 503 with `Retry-After` |
  | A ViewSet write that fails for the server's sake: a statement timeout, a full disk, a missing column | 400 | 500 `internal_error` |
  | A query in a write hook: a unique value is taken | 500 | 409 `conflict` |
  | `atomic_requests`: a unique value is taken, found only at `COMMIT` | 500 | 409 `conflict` |
  | `atomic_requests`: a lock wait that ran out at `COMMIT` on PostgreSQL | 500 | 503 with `Retry-After` |
  | The tenant's database, the registry or the secret store is down | 500 | 503 with `Retry-After` |
  | A path on the main host that no console page has, while the registry is down | 404 | 503 with `Retry-After` |
  | A `*_or_401` or `*_or_403` gate on a host of no tenant | 500 | 404 `not_found` |
  | A write under `atomic_requests` whose tenant could not be looked up | 500 | 503 with `Retry-After` for an outage, 404 when a resolver says there is no such tenant, 500 for a wrong setup |
  | The same for a signed request (`hmac_auth`) with a tenant's key, a request with an idempotency key, and the session layer | 503 | the same three |
  | Media: a unique value is taken, such as a collection's `slug` | 500 | 409 `conflict` |
  | Media: the body is too large to check the rights | 403 | 413 `payload_too_large` |
  | The request timeout, code only | 504 `internal_error` | 504 `gateway_timeout` |
  | MCP `/token`, `atomic_requests` that cannot commit, a broken body under `etag` | plain text or empty | the JSON error |
  | The MCP endpoint, a 500 before the call | plain text | a JSON-RPC error |
  | The list of sign-in providers is down | `{"error": "unavailable"}` | 503 `service_unavailable` |

  - `RustangoError::Forms` now has `details` with the messages of each field.
  - The text of an app's 5xx `ApiError` is no longer sent on a router without an error format either. It goes to the log. For a note your users should read, use `ApiError::unavailable("back at 10:00", 600)`.
  - `ExecError::is_transient()` is `true` for `SQLITE_LOCKED` too, so `atomic_retry` runs such a block again.
  - The text for an unknown tenant is always `unknown tenant`. Before, some routes said `tenant not found`.
  - Media: a row that is not there is `MediaError::NotFound { what, id }`, not `MediaError::Other("... not found")`.
  - `TenantRejection` has the new variant `Unavailable`. `Internal` now means a wrong setup only.
- **Scripts that read the output of `about`:** the line `DATABASE_URL:` is now `database:`.
- **`rustango-schedules` must be 0.2.** Version 0.1 works only with rustango 0.98. Change its version in `Cargo.toml` and keep your features; your code and your tables stay the same.
- **Runtime models are a crate now, `rustango-dynmodels`.** `rustango::dynmodel` and the feature `dyn_models` are gone. Nothing changes in your database, and the names stay the same.

  1. Add the crate, with your database, plus `admin` or `tenancy` as in your app (needed for `viewset` and `DynRouter`). Take `dyn_models` out of the `rustango` features:

     ```toml
     [dependencies]
     rustango-dynmodels = { version = "0.1", features = ["postgres", "tenancy"] }
     ```

  2. Change the path from `rustango::dynmodel` to `rustango_dynmodels`. Look at grouped imports too, a plain search does not find them:

     ```rust
     // before
     use rustango::{dynmodel::DynModel, sql::Pool};
     // after
     use rustango::sql::Pool;
     use rustango_dynmodels::DynModel;
     ```

  3. `DynModel::pk()` returns an `Option` now: `None` for a table with a composite key or none, which used to be an error at `reflect`. If your table has one key column, add `.unwrap()` or handle `None`.
  4. A table name with `__` is no longer refused. If you relied on that rule, check the name yourself.
  5. Log filters: the target `rustango::dyn_models` is now `rustango_dynmodels`.
  6. A `ViewSet` over a runtime model checks its filter backends on writes too. A `POST`, `PUT` or `PATCH` that would leave a row outside a filter answered 201 or 204 before; now it answers 403 and saves nothing. Other `ViewSet`s do not change.

  7. A row that breaks a check about one column is a 422 with the field in `details`; it was a 400. A `DynModelError` that leaves your own handler with `?` has the answer of `DynRouter`; a refused value was a 500 there.

  If you had the feature through `batteries`, no feature name is wrong, so the build stops at the import:

  ```text
  error[E0432]: unresolved import `rustango::dynmodel`
    |
  1 | use rustango::dynmodel::DynModel;
    |               ^^^^^^^^ could not find `dynmodel` in `rustango`
  ```

  If you named `dyn_models` yourself, Cargo stops first:

  ```text
  package `app` depends on `rustango` with feature `dyn_models` but `rustango` does not have that feature.
  help: there is a feature `_dynmodels` with a similar name
  ```

  Do not follow that help line: `_dynmodels` is internal and gives you no models. Remove the feature and add the crate.

- **Cookies are `Secure` unless `RUSTANGO_ENV` is `dev` or `test`.** This is for apps that do not set `[security] secure_cookies`. Before, only `prod` had `Secure` cookies.

  | `RUSTANGO_ENV` | Before | After |
  |---|---|---|
  | `prod` | `Secure` | `Secure` |
  | unset, `staging`, any other name | plain | `Secure` |
  | `dev`, `test` | plain | plain |

  On a server with HTTPS you do nothing. If you work over plain HTTP and the login does not stick, set `RUSTANGO_ENV=dev`, or choose in code:

  ```rust
  // first in main, for local work only
  rustango::auth::signed_cookie::set_secure_cookies(false);
  ```

  Where cookies become `Secure`, some get a `__Host-` name, so a login that is open during the change may have to be done again. Links from the operator console into a tenant use `https`, except on a loopback host. If your tenants are on plain HTTP, set `RUSTANGO_TENANT_SCHEME=http`.

  **Check your servers for `RUSTANGO_ENV`.** An app that loads settings reads `config/dev_settings.toml` when the variable is not set. In a new project that file has `secure_cookies = false`, so the login cookies are plain. The setting still wins, but the server now warns at start. Set `RUSTANGO_ENV=prod` on a server and `RUSTANGO_ENV=dev` on your laptop.
- **A ViewSet throttle counts per signed-in user**, no longer per IP. People behind one office address do not use up each other's limit, and one user cannot get a new limit from a new address. Requests with no login, or with a bad one, still count by IP. Without the `tenancy` feature only a `SessionLayer` login (feature `sessions`) is a known user, and all other requests count by IP as before. `KeyBy::User` in the rate limiter follows the same rule. To keep the old way:

  ```rust
  // before
  .throttle_all(60, 60)
  // after, still by IP
  .throttle(ViewSetThrottle::all(60, 60).with_key(ThrottleKey::Ip))
  ```

  Do this, or limit the sign-up route, if anyone can create accounts in your app.
- **ViewSet throttles use the shared cache** if the app has one. The limit is then for all servers together, not for each. If you made the number smaller because you run several servers, set it back. Each request with a limit makes one more cache call. This works in every build that has ViewSets; Redis also needs the `cache-redis` feature. Do you use a database cache and `atomic_requests`? Then give the cache its own pool, or each server counts alone and the log says so once.
- **Each ViewSet mount has its own limit**, by its full path. If you nest one ViewSet router in two places, a caller now has one limit for each place.
- **`ThrottleRule` is built with `new`:**

  ```rust
  // before
  ThrottleRule { max: 10, window_secs: 60 }
  // after
  ThrottleRule::new(10, 60)
  ```
- **New `[tenancy]` pool settings.** Nothing changes until you set them. A number you changed in `TenantPoolsConfig` wins over the setting. `check --deploy` may show a new warning when you have more active tenants than cached pools.
- **A transaction can end with your own error.** `atomic`, `atomic_with` and `atomic_retry` have a third type parameter, the error: any `E: From<ExecError>`. Most code compiles as it is. Two kinds of calls need one small change:

  1. The compiler says "type annotations needed". This happens when the block ends in `Ok(..)` and its result goes into `?`, `.unwrap()` or `let _ =`, so nothing names the error. Name it in the last line of the block. The same goes for the `atomic!` macro:

     ```rust
     // before
     atomic(&pool, move |_tx| Box::pin(async move {
         post.save(&p).await?;
         Ok(())
     })).await?;
     // after
     atomic(&pool, move |_tx| Box::pin(async move {
         post.save(&p).await?;
         Ok::<_, ExecError>(())
     })).await?;
     ```

  2. Types written out on the call get one more: `atomic::<_, ()>(..)` becomes `atomic::<_, (), ExecError>(..)`.

  You no longer need a made-up database error to cancel a block:

  ```rust
  // before
  let r = atomic(&pool, move |_tx| Box::pin(async move {
      if left == 0 { return Err(ExecError::Driver(sqlx::Error::RowNotFound)); }
      Ok(())
  })).await;
  // after: ShopError is From<ExecError>
  let r = atomic(&pool, move |_tx| Box::pin(async move {
      if left == 0 { return Err(ShopError::OutOfStock); }
      Ok(())
  })).await;
  ```

  To use your own error with `atomic_retry`, implement `RetryError` for it: return the `ExecError` inside, or `None` when there is none. The framework's errors that hold an `ExecError` have it; `Box<dyn Error>` does not, because it can hide a deadlock.
- **Foreign keys in admin forms are a `<select>`**, no longer an input for the id. Browser tests that type an id must choose an option now. Posted forms do not change. To keep the old input for a field, name it in `raw_id_fields`. If a target has more than 100 rows, give it `search_fields`: its search input finds rows only by those columns.
- **`with_fk_display(true)` never shows a secret.** If the target's `display` field is a secret, `<column>_display` holds the target's primary key now, or the word `set` if the key is a secret too.
- **`sort` is now a word of the admin list.** If a model has a field named `sort`, the address `?sort=5` no longer filters by it. The filter links on the page already use the new form, `?sort__exact=5`; change only your own saved links. If you registered a list filter with the parameter name `sort`, give it another name.
- **A negative `limit` or `offset` is refused** with `QueryError::NegativeSlice`, also through `paginate`, `for_page`, `take` and `chunk`. If you used `limit(-1)` on SQLite for "no limit", leave the call out:

  ```rust
  // before
  Post::objects().limit(-1).fetch(&pool).await?;
  // after
  Post::objects().fetch(&pool).await?;
  ```

- **A union with a bad branch returns an error** from `compile()` and every terminal. `union`, `union_all`, `intersection` and `difference` used to panic.
- **A misspelled column in an aggregate or in `having` is `ExecError::Query(QueryError::UnknownField)`**, no longer a driver error, and it comes before the query runs. Change code that matched the driver error.
- **Data steps of engine v2 get a new hash.** Run `apply` once with 0.99.0 before you change the Rust compiler, or change or reformat a step. After that, comments, spaces, line breaks and trailing commas no longer count; braces that a formatter adds or removes still do, and so does a comma after a closure's last parameter. That run knows the old hashes and writes the new ones; no step runs again. It is safe when several servers start at once. An applied step whose old hash it cannot read any more gives one warning and gets the new hash. The same goes for an applied step you really changed before the upgrade: it warns once and then stays quiet, so read the warnings of that first run. A partial or failed one is refused with `MV2-E032`, as for changed code: check the step, then use `--accept-step-change`. A server still on 0.98 does not know the new hash: it warns that an applied step changed, and it refuses a partial or failed one with `MV2-E032`. So finish such steps before the upgrade, or run `apply` only with 0.99.0 from then on.
- **A purge can end with "in use".** `purge-tenant`, the console and `decommission` waited for another session's lock for as long as it was held. Now they stop after about 15 seconds with `TenancyError::InUse`. The tenant is then switched off but nothing is dropped: end the other session and purge again. When something is gone already, the error is `TenancyError::PurgeStopped` instead: its text names what is gone and `report` holds the details. `TenantDbError::InUse` covers locks too, its text changed, and it becomes `TenancyError::InUse`.
- **A purge has a new order.** The steps are now `deactivate`, `list_media`, the drop, `drop_login`, `purge_media`, `remove_org`, `delete_record`. Media files go after the drop, not before. Change code that reads the step names of a run. `decommission` now records its purge as a run too, so the registry needs its migrations applied first. If 0.99.0 stopped a purge, finish it with 0.99.0: 0.98 does not know the media list, so the files would stay in storage.
- **`LoginError` has the new variants `GrantedByOthers` and `Kept`.** A login's drop returns `GrantedByOthers` when rights stay that your admin login may not take back. Each `KeptGrant` has the `database`, the `grantor` and the `sql` to paste. `Kept` means that a purge or a storage move left the login on the server, turned off when `off` is true. If `off` is false, the login still works: either turning it off failed, or it owns a database or data that another app may use. Run `off_sql` when nothing else logs in as it.
- **With the `totp` feature, a tenant host now serves `/account/totp`, `/account/totp/disable` and `/login/totp`.** Before, an app with its own routes answered 404 there. If your app has a route at one of these addresses, it keeps the methods it names, such as `GET`, and the two-factor page does not work there. A route made with `any(..)` stops the server at start. Move one of the two: `account_totp_url` under `[routes]` moves the two-factor page, and the code step follows `login_url`.
- **A too big integer `sum` fails on MySQL and MariaDB.** `sum` over an integer column returned 9223372036854775807 when the real total was larger. Now the query fails, as on PostgreSQL and SQLite. If your totals can get that big, store the column as a `Decimal`: its sum is exact.
- **An SSO provider's session limit counts for JWT logins too.** If a provider has `session_ttl_secs = 3600`, the tokens from `/sso/redeem` end after one hour, also when the client refreshes them. The user then signs in again. Providers without a limit do not change. A login made before the update keeps its old length. During a rolling update, a refresh answered by a 0.98 server drops the limit, so update all servers. The token holds the end in a new claim, `sxp`: this name is now reserved, so rename a custom claim of your own that uses it.
- **`/logout` ends the session before it looks at the body.** A request with `Content-Type: application/json` and an empty body got a `400` and stayed logged in; now it gets `204` and the session ends. A broken body still gets its `400`, but the session of the bearer token has ended by then. Nothing to change in your code.
- **`sign_now` writes `X-Date` with nanoseconds**, such as `2026-12-22T10:15:30.123456789Z`. Servers on 0.98 accept it, so clients and servers can be updated in any order. If you sign requests in another language, and your server has a nonce store or a shared cache, use a date with milliseconds or better, and never the same one for two requests.
- **A `sum` over a joined decimal or float column has another type.** It was a rounded `SqlValue::I64`; now it is a `Decimal` or an `F64` with its fraction. On SQLite, `annotate_sum`, `annotate_avg`, `annotate_max` and `annotate_min` over a related column read as the type of that column, as on the other databases. Change code that matched the old type. A known integer column, joined or not, still sums to an `i64`. Only a hand-built `AggregateQuery` over a column no model declares changes: its integer sum is a `Decimal` on PostgreSQL and MySQL.
- **`reverse_has` exists helpers and `through(...)` accessors skip soft-deleted rows.** `Post::comments_exists_expr()` no longer matches a post whose only comments are trashed, and `country.posts_through()` no longer reaches posts through a trashed user. Global scopes of the inner model apply too, as in `where_has`. To count trashed rows, build the subquery yourself with `QuerySet::with_trashed()`.
- **`delete()` and `update()` refuse a `distinct_on` queryset** with `QueryError::DistinctOnDml`. They used to write every matching row. Read the keys first, then write with `filter("id__in", keys)`. A `Prunable` that returns such a queryset fails too, also with `--pretend`.
- **A filter after a set operation is an error.** `a.union(b).filter(..)` filtered only `a`. Now `compile()` and every call that runs the query return `QueryError::AfterSetOperation`; the same goes for `exclude`, joins, `distinct`, `select_related`, `with_trashed` and scope changes, and for `find`, `contains_pk` and `in_bulk`, which filter themselves, and for a set operation as the child queryset of a prefetch. Filter each queryset before you combine them: `a.filter(..).union(b.filter(..))`. And `a.none().union(b)` now returns the rows of `b`; it returned nothing.
- **MySQL and MariaDB: an `update` that swaps values through JSON paths or subqueries is refused**, as a plain `a = b, b = a` swap already was. It used to store a wrong value. Write it in two updates.
- **Finish a half-done migration before you upgrade, if you can.** On PostgreSQL and SQLite, 0.98 could undo too little after a run that stopped part way. 0.99 reads plans that 0.98 stored: it works out the missing part, or it refuses and names the command to run first. If 0.98 already planned the rollback, `dbmigrate down` finishes it and warns about the operations it left out; undo those by hand. To look for damage from an earlier `down`, run `dbmigrate check --drift`.
- **`migrate-tenant-storage` refuses a tenant with sibling schemas.** This applies when you use `[tenancy.schema_aliases]`. The command cannot move those schemas, so it stops before it changes anything. Keep the tenant where it is, or create a new tenant in the other mode and copy the data of all its schemas into it. If you moved such a tenant with 0.98, its sibling data is still in the old database: copy it before you drop anything there.
- **`dbmigrate down` runs one more statement for an archived column.** It adds an index to the archive table before it copies the values back. Archives made by 0.98 get it too. You do nothing, and no migration file or checksum changes.
- **Wrong arguments exit with 65 in every command.** Some commands used to exit with 1. The message no longer starts with `tenancy validation:`. A script that looks for exit code 1 after a mistyped flag must look for 65. A Job with `podFailurePolicy` on `[65]` needs no change.

  | You run | Before | After |
  |---|---|---|
  | a tenant command with an unknown flag, a missing argument or a bad value | 1 | 65 |
  | `run-server`, `run-workers` or `dbshell` with an unknown flag | 1; `dbshell` ignored it | 65 |
  | your own `ArgSpec` command, or `schedules`, with a wrong argument | 1 | 65 |
  | `--all-tenants` with a wrong argument for your command | 1, once per tenant | 65, said once |
  | `status`, `showmigrations`, `about`, `docs`, `version`, `db:info`, `createeventstable`, `init-tenancy`, `wizard` with any argument | ignored, the command ran | 65 |
  | any built-in command with `--help` | 0, 1 or 65 | 0 |
  | a refusal, such as a tenant that does not exist or a wrong `--confirm` | 1 | 1 |
  | `cargo rustango new` with a wrong argument | 1 | 2 |

- **`TenancyError::Usage` and `MigrateError::Usage` are new.** They hold the `ArgError` of a wrong argument. Code that matched `Validation` for one must match `Usage` now:

  ```rust
  // before
  Err(TenancyError::Validation(why)) => eprintln!("{why}"),
  // after
  Err(TenancyError::Usage(e)) => eprintln!("{e}"),
  Err(TenancyError::Validation(why)) => eprintln!("{why}"),
  ```

  A command of your own can return `ArgError::new("--days needs a number")` for the same exit code.
- **`RunKind::ALL` has seven kinds.** `RunKind::Setup` is the run **Rerun setup** opens. Code that names the array type, such as `let all: [RunKind; 6] = RunKind::ALL;`, needs `7`; a loop over it needs nothing. A run row whose kind an older build does not know reads as a provision there.
- **`create-tenant <slug>` on MySQL or SQLite with no `--database-url` or `--server`** now creates the database on the default saved server (the only active one, or `[tenancy.provision] default_server`). It used to refuse. A script that relied on the refusal must pass a flag.
- **Admin buttons for custom views.** A `register_admin_view!` GET view with a label now shows a button on its table's list page (no path param) or a row's page (`{id}/path`). Pass `""` as the label to keep a view without a button.
- **The registry admin's Organizations page has New tenant and Tenant actions** when tenant provisioning is on. To hide them from a user, do not grant `rustango_orgs.add`, `change` or `delete`.
- **`DatabaseName` accepts `_`** (`app_0a1b2c3d4e5f_web`); it still needs a letter or digit at each end. Code that relied on `_` being refused must check itself.
- **Typed naming errors.** `DatabaseNameTemplate::parse` returns `TemplateError` (was `String`). A name-only create returns `TenancyError::Naming(NamingError::…)` for no name, no free slug, no free database name or no default server; match it instead of `Validation`. `provision::default_server` returns `DefaultServer` instead of `Option<String>`: use `.name()`.
- **`migrate` adds a column to `rustango_tenant_databases`.** `made_by_app` is on for a database an app's setup made, and off for every row you have now: those are the tenants' own databases. Run `migrate` (engine v1: `makemigrations`, then `migrate`) on the registry before you start the new version. It adds one column with a default and changes no row. Without the column, creating or purging a tenant on a saved server fails.
- **Two saved servers and no default refuse a name-only create.** Set `[tenancy.provision] default_server`, keep one server active, or name a server. Only a registry with no saved server falls back to schema mode.

- **A ViewSet `PUT` no longer renames its row.** With `lookup_field` or `upsert_on_put()`, a body that names another key than the URL is a `400`. Before, `PUT /pages/about` with `"slug": "team"` moved the page, and another primary key was ignored. Rename with `PATCH`, or leave the key out.
- **Admin "Save and continue editing" redirects to `/<table>/<pk>/edit`**, not to the detail page. This matters only to a test or a script that reads the `Location`.
- **Over-long role names and codenames fail with `GrantRefusal::TooLong`.** Before, a grant or a new role failed with `TenancyError::Exec`, and `revoke_role_perm` or `clear_user_perm` did nothing and returned `Ok`. Check with `max_codename_len()` and `max_role_name_len()` first.
- **A tenant page whose database is down answers 503, not 500**: sign-in, admin, logout and `/api/auth`. An alert or a test that waits for the 500 must expect 503.
- **More answers are a 503 with `Retry-After` during an outage.** ViewSet reads, the HTML views, the console and the cached session store answered 500. A Bearer token whose revocation store is down got a 401; the client should now retry and keep the token.
- **New variants for an outage:** `AdminError::Unavailable` and `AuthError::Revocations`. Both enums are `#[non_exhaustive]`, so a `match` still compiles; map them to a 503.
- **A tenant lookup ends after the pool's acquire timeout plus 5 seconds**, also in a resolver of your own. A resolver that needs longer must cache its answer.
- **Setting `active` on a tenant whose create did not finish is refused** in the registry admin and with a 409 by a ViewSet over `rustango_orgs`. Resume the create instead.
- **`TenantPools::ddl_pool(org)` opens a new small pool on every call**, also for a tenant with its own PostgreSQL or MySQL database. Take it for a table change, then call `close().await` on it. Do not use it for each request: `scoped_pool(org)` is the shared one.
- **A taken tenant name is `TenancyError::Taken(TakenName)`.** Before, it was `Validation` with a text that said "drop it first". If you match that text, match the variant. Progress streams have a new `ProvisionEvent::SlugChanged`, sent when a slug made from a name was just taken and the next one is used, so read the final slug from the outcome.
- **`AuthFlowError::Database` holds a `DatabaseFault`, not a `String`.** It still prints the same text. `is_try_later()` says whether to answer 503 or 500. `AuthFlowError::from(exec_error)` builds one.
- **`JtiBlacklist::session_ended` returns a `Result`.** On an error refuse the request with a 503 and keep the cookie.
- **A second factor or an SSO password rule that cannot be read is a 503**, not a 401 or a page with a wrong-code text. `ModelBackend` returns `AuthError::Exec` for it, and `authenticate_user` an error instead of `None`.
- **`user_login_failed` comes more often.** It now also reports a sign-in that a rate limit or the account lock refuses (`AuthFailureReason::Locked`), a wrong authenticator code, and a sign-in that fails at the identity provider (`Other`, with no username). If you count these signals for an alarm, look at `reason`.
- **Runtime models: a REST table the caller may not view is a 404.** Before, a signed-in caller without `{table}.view` got 403. Who may view it and lacks the right for the write still gets 403, and without a login it stays 401. A caller with only `{table}.add` can still add.
- **Runtime models: a delete asks for the tables behind the links.** Give the role `{other}.delete` for a link with `CASCADE`, or `{other}.change` for `SET NULL`, or the delete is a 403.

## 0.98.0

- **The Jobs page.** `migrate` adds a nullable `budget` to `rustango_jobs`, and `budget`, `max_attempts` and an index on `job_id` to `rustango_jobs_failed`; old dead rows retry with one more run. `migrate` adds four codenames under `rustango_jobs`; grant `rustango_jobs.view` to users who should see the page (a superuser already does). Workers still on an older version do not record the runs of a job they bury, so its retry gives one. The admin path `__jobs` is taken: a model whose table is named `__jobs` now stops the admin build, so rename it.
- **`migrate` adds job run history storage.** `rustango_jobs` gets a nullable `started_at`, and each tenant (or the single database) gets an empty `rustango_job_runs`. Nothing is written until you call `run_history(RunHistory::new())`. Without the table jobs run as before, with one warning per database. Workers on an older version do not write runs.
- **Boot indexes on PostgreSQL are built `CONCURRENTLY`** when the table has rows and no `atomic` block is open. Boots take an advisory lock per table while they build, so a second boot waits for the first, and a build waits for transactions already open: end long ones before you deploy. An index a crashed build left invalid is dropped and built again.
- **`ViewSetThrottle::all` and `throttle_all` also limit the new ViewSet actions**, through the new `actions` field. Nothing changes for a ViewSet without actions.
- **`migrate` adds job limit storage.** `rustango_jobs` and `rustango_jobs_failed` get the nullable `limit_key` and `limit_max` columns, and each tenant (or the single database) gets `rustango_job_gate` with one row. Update every worker to 0.98 before dispatching with `Dispatch::limit` or setting `per_tenant_cluster`: an older worker claims limited rows without the limit.
- **`Dispatch` has a new private field and `QueueName`, `JobLimit` and `QueueLimits` are new types.** `per_tenant` now sizes the unnamed queue only; named queues have their own. A bad queue name or limit is the new `JobError::Invalid`, and a limit on a database without the gate is `JobError::TableMissing`.
- **A dead job keeps its limit only when `rustango_jobs_failed` has the limit columns.** Run `migrate` before you use limits: a job that died without those columns comes back without its limit.
- **`migrate` splits the pickup index on PG and SQLite.** `rustango_jobs_free_idx` and `rustango_jobs_limit_idx` cover `(queue_name, run_at)` for free and limited rows; MySQL keeps `rustango_jobs_limit_idx` on `(limit_key, run_at)` and filters free rows out of `rustango_jobs_queue_idx`.
- **`migrate` creates a `rustango_events` table** in the single database and in every tenant when the `sse` feature is on. It stays empty until you use `ClusterEventBus::table` or `Cli::mcp_events`.
- **`PgEventBus::connect` is gone.** Use `connect_postgres` with an `EventChannel`:

  ```rust
  // before
  let bus = PgEventBus::connect(&pool, "notifications", 100, &secret).await?;
  // after
  use rustango::http::sse::{EventChannel, EventScope, PgEventBus};
  let channel =
      EventChannel::new(EventScope::global("my-app"), "notifications", &secret).capacity(100);
  let bus = PgEventBus::connect_postgres(&pool, channel).await?;
  ```

  The channel on the wire is a new one. During a rolling deploy, old and new processes do not hear each other's events; it ends when the last old process is gone.
- **`grant_skill` and `revoke_skill` join your `atomic` block.** Open MCP streams are told after the block commits, no longer at once. With `Cli::mcp_events` on, a grant fails when `rustango_events` is missing: run `migrate` first.
- **Give all job workers on one database the same heartbeat and `reclaim_stuck_after`.** Workers free each other's dead job limit seats, so they must agree on when a worker is dead.
- **Tenant pools no longer create SQLite files.** A database-mode SQLite tenant whose file is missing fails with the new `TenancyError::DatabaseMissing`, even with `mode=rwc` in its URL or in `url_template`. Provision the tenant, or run its migrations, before it serves requests; both still create the file. `dbmigrate` reads and the console's connection test no longer create it either.
- **A dropped `DbTx` keeps its connection.** It is rolled back by the release ping and reused, no longer closed; one dropped during its `commit` or `rollback` is still closed.
- **Engine v2 with tenants: run `seed-permissions` once.** It adds the content types and permission codenames that earlier versions left out. Tenants that get a new migration are filled on their own.
- **A job with no handler in this process is no longer held locked.** A database queue and `TenantJobs` unlock its row at once and do not pick that job type again until a handler is registered. Monitoring that looked for such rows by `locked_at` should look for old unlocked rows (`run_at` in the past) instead, or for the warning logged once per job type.
- **Engine v1 index names must be free.** A v1 `CreateIndex` on PostgreSQL or SQLite whose name an existing index holds now fails, as on MySQL, instead of leaving the column unindexed. Drop or rename the old index first.
- **Registration structs are built with `new`.** The `register_*!` macros work as before. An app that fills a struct by hand for `inventory::submit!` gets a compile error: `AdminCustomView`, `AdminDerivedField`, `ComputedField`, `AdminListFilter`, `InlineAdmin`, `InlineAdminGeneric`, `AdminSuperuserFields`, `ObjectPermission`, `QuerySetScope`, `MigrationCallback`, `NamedRoute`, `McpTool`, `McpResource`, `ContextProcessor`, `TemplateFilter` and `TemplateFunction` are `#[non_exhaustive]`. Use the macro, or `Type::new(..)` with the required fields in their old order; the optional ones are methods (`ComputedField::new(..).link(f)`).
- **`migrate` creates a `rustango_cache` table** in the single database and in every tenant when the `cache` feature is on. A table you already have is kept as it is.
- **`run-workers` refuses a shared `DatabaseCache` in the registry's database.** Give `configure_shared` Redis or a `DatabaseCache` on another database. The web process is not affected.
- **An `AdminDerivedField` hook takes one `DeriveContext`**, not two arguments:

  ```rust
  // before
  fn slug<'a>(
      values: &'a mut Vec<(&'static str, SqlValue)>,
      before: Option<&'a serde_json::Value>,
  ) -> DeriveFuture<'a> { /* .. */ }
  // after
  fn slug<'a>(ctx: DeriveContext<'a>) -> DeriveFuture<'a> {
      let DeriveContext { values, before, .. } = ctx;
      /* .. */
  }
  ```
- **`--all-tenants` is now a framework flag.** With `Cli::tenancy()` it comes
  out of an app command's arguments and runs the command once per active
  tenant. If your command reads `--all-tenants` itself, drop that loop or
  rename your flag.
- **`AzureIdentity` moved to `rustango::azure`.** Import `rustango::azure::AzureIdentity`; `rustango::storage::azure::AzureIdentity` is gone. `AzureIdentity::workload_identity_from_env()` returns `AzureAuthError::NotConfigured`, not `StorageError::Io`.
- **Azure storage fetches tokens with its own client.** A storage's `with_http` client no longer carries the token request. For a private root certificate there, build an `AzureCredential`, call `with_http` on it, and pass it with `AzureConfig::with_credential`.
- **`Secrets::require` returns `SecretsError::NotFound(key)`** for a missing secret, not `SecretsError::Backend`. A `match` on `Backend` for that case should match `NotFound`. `SecretsError` gains `NotFound`, `Invalid`, `Denied` and `Unavailable`.
- **`Storage` has a new method, `list`.** Its default returns an error, so an app's own backend still builds; a wrapper around another backend should forward it.
- **`HttpClient` retry waits are random.** Each backoff is between half and all of the old fixed value. A test that timed exact waits should allow that range.
- **`AzureIdentity` variants are `#[non_exhaustive]`.** Build them with `AzureIdentity::client_secret(..)`, `workload_identity(..)`, `user_assigned(..)` or `managed_identity()`. A client secret or workload identity login URL (`token_url`, `AZURE_AUTHORITY_HOST`) must be `https`.

## 0.97.2

- **SQLite memory statistics are off on every rustango SQLite pool**, not only when `configure_pools` ran first: the first SQLite open applies the env-only setting (`RUSTANGO_DB_SQLITE_MEMORY_STATS`). A `[database] sqlite_memory_stats = true` read after that open no longer takes effect; set the env var instead.

## 0.97.0

- **rustango runs its own connection pool.** `Pool`'s variants hold `rustango::sql::PgPool` / `MySqlPool` / `SqlitePool` (`DbPool<DB>`), not sqlx's pools. Replace `sqlx::PgPool` with `rustango::sql::PgPool`, `sqlx::postgres::PgPoolOptions` with `rustango::sql::PgPoolOptions` (same builder names), `sqlx::Pool<DB>` with `rustango::sql::DbPool<DB>`, and `sqlx::pool::PoolConnection<DB>` with `DbConn<DB>`. `From<sqlx::PgPool> for Pool` (and the MySQL/SQLite ones) is gone: build pools with `Pool::connect*` or the rustango options, which convert with `From`. `as_postgres()` / `as_mysql()` / `as_sqlite()` still borrow the typed pool: it is a sqlx executor (`query(..).fetch_all(pg)`), and `acquire()` hands out a `DbConn` that derefs to `&mut sqlx::PgConnection`. `begin()` returns a `DbTx` (deref to the driver connection, `commit` / `rollback`); `TxConn`'s variants hold one. `after_connect` closures take one argument (`|conn|`); `before_acquire` / `after_release` are gone (use `test_before_acquire` / `idle_ping_after`). `PgListener::connect_with` needs a sqlx pool: build a one-connection `sqlx::postgres::PgPoolOptions` pool from `pg.connect_options()`. `sqlx::Acquire` is not implemented: call `pool.acquire()` / `conn.begin()`, and run queries in a `DbTx` through `&mut *tx`. Prefer `&mut conn` over `&mut *conn`: only the first is tracked, the second gets a ping on release. Close a connection after a raw `BEGIN` with `conn.close_on_drop()`. An in-memory SQLite pool keeps one extra connection open, however it was built, so the database outlives a discarded connection. `size()` counts a discarded connection until its close finishes. `min_connections` above `max_connections` is capped.
- **SQLite under WAL now commits with `synchronous = NORMAL`**, not `FULL`. An app crash loses nothing, but a power cut or OS crash can lose the last commits. Set `[database] sqlite_synchronous = "full"` (or `RUSTANGO_DB_SQLITE_SYNCHRONOUS=full`) to keep the old behaviour. `PoolTuning` and `DatabaseSettings` gain a `sqlite_synchronous` field.
- **SQLite memory statistics are off** once `configure_pools` runs at boot (`Cli::with_settings` calls it) before any rustango SQLite pool opens: `sqlite3_memory_used` reads 0 and a soft heap limit does not apply. Set `[database] sqlite_memory_stats = true` (or `RUSTANGO_DB_SQLITE_MEMORY_STATS=true`) to keep them. An app that opens SQLite itself before that can build with `LIBSQLITE3_FLAGS=-DSQLITE_DEFAULT_MEMSTATUS=0`.
- **File-backed SQLite pools checkpoint their WAL**: every second while it is over 4 MB, without the write lock; past 64 MB they truncate it, which holds writers back for up to 100 ms. That costs one connection and one thread per pool while writes happen. Tune it with `[database] sqlite_checkpoint_ms` / `RUSTANGO_DB_SQLITE_CHECKPOINT_MS`, `0` to turn it off. A deferred transaction (plain `BEGIN`) that reads and then writes can get `database is locked` during a truncate: begin it with `BEGIN IMMEDIATE`, as `atomic()` and `tx()` already do. `PoolTuning` gains `sqlite_memory_stats` and `sqlite_checkpoint`, `DatabaseSettings` gains `sqlite_memory_stats` and `sqlite_checkpoint_ms`.
- **Tenant SQLite databases switch to WAL, permanently** (WAL is stored in the file), with `synchronous = NORMAL`, and gain `-wal` and `-shm` files. Back them up with `VACUUM INTO` or the SQLite backup API, or checkpoint first: copying the main file alone misses recent commits. WAL needs shared memory, so keep SQLite files off NFS and SMB.
- **SQLite refuses double-quoted strings.** Once a rustango SQLite pool is built, every SQLite connection the process opens reads `"x"` only as a name, so raw SQL with a double-quoted string now fails with `no such column`. Quote strings with single quotes:

  ```rust
  // before: worked on SQLite only
  raw_execute_pool(r#"UPDATE t SET state = "done""#, vec![], &pool).await?;
  // after
  raw_execute_pool("UPDATE t SET state = 'done'", vec![], &pool).await?;
  ```
- **The prod tier refuses state kept in one process.** Before it migrates, `runserver` and `server::Builder::serve` stop when the account lockout counts per process or in a `NullCache` and a login route is mounted (the admin with session auth, `JwtAuth`, or tenancy): set `[cache] backend = "redis"` or call `cache::configure_shared` (a `DatabaseCache` works) before `run()`. An app that mounts no login is no longer refused. `JwtLifecycle::with_jti_store`, `JwtBackend::with_jti_store`, `auth_routes::JwtAuth::new` and `TenantAdminBuilder::build` panic on an `InMemoryJtiStore`. A `console` or `memory` mailer given to `Cli` (or named in `[mail] backend`) stops the boot; off prod it warns.
- **`Cli::jobs` and `Cli::scheduler` are refused with `Cli::tenancy`** (`JobsUnderTenancy`, `SchedulerUnderTenancy`): their pool would be the registry, which workers never write. Use `Cli::tenant_jobs`. `Mailer` has a new default method, `is_process_local`.
- **A `[mail] backend` is built at every boot** by `Cli`, so a bad smtp or file config stops the boot, and handlers get `Extension<BoxedMailer>`. With tenancy and `[mail] from_address` the same mailer mails a new tenant's first admin, as `Builder::first_admin_mailer` does.
- **Queued emails are sealed** (`EmailJob` is `PayloadCodec::Sealed`), so a database queue needs `RUSTANGO_SECRET_KEY` (32+ bytes on prod) to dispatch one; on prod a queue with the email job registered refuses to start without it. A plain email row an older release queued is never run by the new one: drain the email queue first, or keep an old worker up until it has; otherwise the row dead-letters after `MAX_ATTEMPTS`. `email` now turns on `_aead`.
- **`ApiError` fields are private.** Use `status()`, `code()`, `message()` and `details()` instead of `.status`, `.code`, `.message`, `.details`.
- **Framework errors have one format, on by default.** Under `Cli`, `AppBuilder` and the tenancy `Builder`, these bodies change:
  - an unknown path (404) and a wrong method (405, `Allow` kept): empty → error JSON;
  - a panic 500, the request-timeout 504 and the default CSRF 403: plain text → JSON;
  - the rejections of the form, path and JSON extractors of the admin, generated views and tenancy pages: plain text → JSON;
  - the auth gates (`login_required_or_401`, `user_passes_test_or_403`, `permission_required_or_403`, `superuser_required_or_403`): empty 401/403/500/503 → JSON;
  - the generated views' access rules (401/403/503), their object-permission 403, their 404 (a hidden object and a missing one send the same body) and 400s, the IP filter 403, the admin Basic-auth 401 (`WWW-Authenticate` kept) and the SSO invite page 403: plain text or empty → JSON. These are JSON even on a router without the renderer.
  - An app's 5xx `ApiError` message is replaced by fixed text (such as `internal server error`) unless `RUSTANGO_DISCLOSE_ERRORS` is on; `details` is kept. The framework's fixed 503/504 messages stay: maintenance still says `under maintenance`, the timeout `request handler exceeded the configured timeout`.

  Pick RFC 7807 with `[errors] format = "problem"`, `Cli::error_format` or `AppBuilder::error_format`; an unknown `format` value refuses boot. On your own router, `ErrorFormatRouterExt::error_format`. To get the format on bad bodies in your handlers, extract with `rustango::http::{Json, Form, Query, Path}`. `ProblemDetails` no longer needs `admin`. Responses your handlers build without `ApiError`, and your router's own `.fallback()`, are unchanged.
- **`json_path` takes a `JsonAs`.** Replace `true` with `JsonAs::Text` and `false` with `JsonAs::Json`; a `JsonPath { as_text, .. }` pattern becomes `JsonPath { as_, .. }`. PostgreSQL now inlines the keys (`data -> 'a'`), so tests that match the SQL text or count binds need updating.
- **A `filter` key that starts with a JSON field is a key path.** `filter("data__x", ..)` used to fail with `UnknownLookup`; it now filters on key `x`.
- **Bare-admin sessions are `Actor::AdminUser`**, superusers included, in the admin and on routes behind its session gate; no longer `Actor::TenantUser`. Object-permission hooks that match on the actor need the new arm.
- **A table a signed-in user may not view answers 403, not 404**, in the tenant admin and under `admin::Builder::with_user_perms` with session auth, naming `{table}.view`. Without a login it stays 404. Tests or clients that expect 404 there should expect 403. Unserved tables, admin-only tables other than the role and grant tables, and models with `permissions = false` still answer 404.
- **MySQL trigger and function migrations need `SUPER` or a trusting server.** With the binary log on and `log_bin_trust_function_creators` off, a run by a login without `SUPER` that has a pending `raw_sql` trigger or function is refused (`MV2-E038`) before it applies anything. Set `log_bin_trust_function_creators = ON` (managed parameter group on RDS/Azure) or run as a login with `SUPER`.
- A claims hook (`extra_claims`, `issue_pair_with`) that sets `iss` or `aud` now fails with `ReservedClaim`, like `sub`; `with_issuer("")` / `with_audience("")` are no longer stamped as `""`.
- `run-workers` is a new `manage` verb, so a `register_command!` named `run-workers` now fails at startup. It needs an engine v2 project unless `[migrate] boot = "off"`. `run-server` takes `--no-scheduler`.
- `Job` has a new associated const `PAYLOAD` (default `Plain`); `PayloadCodec` is new. After a key rotation run `reseal-jobs --apply` (tenancy: also part of `reseal-tenant-secrets`) before unsetting `RUSTANGO_SECRET_KEY_PREVIOUS`.
- A bare-admin sign-in the rule refuses (non-superusers by default) now gets no cookie and an error on the login form, instead of a session that sees 403s.
- Under `with_user_perms` or a staff role, a write the user may not make is a 403 naming `{table}.{action}`, not the read-only page.
- `GrantRefusal::UnknownCodename` and `GrantRefusal::ManagedElsewhere` are new variants; `TenancyError::PermissionSource` is new.
- `user_permissions` returns codenames in byte order on every backend, not the database's collation order.
- Under `GrantSource::alongside`, `assign_role_tx` / `remove_role_tx` judge a user grantor by the framework tables alone (no pool to ask the source); use `assign_role` / `remove_role` to count source grants.
- A failed permission read in the tenant admin is a 503, not a 500.
- The admin's no-access message no longer wraps the codename in backticks; tests matching the old text need updating.
- Admin staff never clean the audit log, even with `rustango_audit_log.clean_feed`: cleanup stays superuser-only.
- `admin-staff` adds four tables: run `migrate` (engine v2 runs the system app `rustango_admin_staff`, which seeds the `staff` role). Engine v1 projects run `makemigrations` and create the role with `create-admin-role staff --perm auth.access_admin`.
- `ConsoleAccess::AnyActiveUser` on a session-auth admin panics at `build()` on the prod tier; use `AccessAdmin`.
- `ConsoleAccess` is now `rustango::admin::access::ConsoleAccess`; the `tenancy::admin` path still works.
- `[auth.jwt] issuer` and `audience` load again (they failed to load since 0.62.0) and now do something: tokens carry them and a token with another `iss` or `aud` is refused, so tokens minted before you set them stop verifying. `auth_routes::Config` and `JwtSettings` have the new fields; `batteries` now includes `email-smtp`.
- `TracingService`'s response future is the named `tracing_layer::TracingFuture`, not a boxed one. New projects from `cargo rustango new` use mimalloc in the server binary through a default `mimalloc` feature; remove it from `default` for the system allocator.
- The server builds route layers once per route, not per request: a per-request layer that kept state across requests (e.g. `ConcurrencyLimitLayer`) now actually shares it.
- `dyn_models` is in `batteries`. `SqlExecutor` has a new hidden default method. `DynModelError` and the other `dynmodel` types are new and `#[non_exhaustive]`.
- `inspectdb` output can differ for some column types (MySQL `enum` and unsigned ints, PG domains, untyped SQLite columns); diff the generated models before you replace yours.

### Before and after

**The pool.**

```rust
// before
let pg = sqlx::postgres::PgPoolOptions::new()
    .max_connections(20)
    .after_connect(|conn, _meta| Box::pin(async move { /* … */ Ok(()) }))
    .connect(&url).await?;
let pool: Pool = pg.into();
let mut tx = pg.begin().await?;
sqlx::query("…").execute(&mut *tx).await?;

// after
let pg = rustango::sql::PgPoolOptions::new()
    .max_connections(20)
    .after_connect(|conn| Box::pin(async move { /* … */ Ok(()) }))
    .connect(&url).await?;
let pool: Pool = pg.clone().into();
let mut tx = pg.begin().await?; // a DbTx
sqlx::query("…").execute(&mut *tx).await?;
```

```rust
// before: fn takes sqlx's types
async fn report(pg: &sqlx::PgPool) { let mut c: sqlx::pool::PoolConnection<sqlx::Postgres> = pg.acquire().await?; }
// after
async fn report(pg: &rustango::sql::PgPool) { let mut c: rustango::sql::DbConn<sqlx::Postgres> = pg.acquire().await?; }
```

```rust
// before: PgListener from the app pool
let listener = PgListener::connect_with(&pg).await?;
// after: a one-connection sqlx pool on the same options
let own = sqlx::postgres::PgPoolOptions::new()
    .max_connections(1)
    .connect_lazy_with((*pg.connect_options()).clone());
let listener = PgListener::connect_with(&own).await?;
```

**`ApiError` fields.**

```rust
// before
if err.status == StatusCode::NOT_FOUND { log(&err.code, &err.message); }
// after
if err.status() == StatusCode::NOT_FOUND { log(err.code(), err.message()); }
```

**`json_path`.**

```rust
// before
json_path(F("data"), &["type"], true)
json_path(F("data"), &["meta"], false)
// after
json_path(F("data"), &["type"], JsonAs::Text)
json_path(F("data"), &["meta"], JsonAs::Json)
```

**Error bodies.** An unknown path used to send an empty 404; it now sends:

```text
before  404  (empty body)
after   404  {"error":"not_found","message":"not found","status":404}
```

A client that matched on an empty or plain-text body reads the JSON `error`
code instead. To send RFC 7807 bodies:

```toml
[errors]
format = "problem"
```

**`Actor` matches.**

```rust
// before
match Actor::of(&parts) { Actor::TenantUser { id, .. } => owner == id, _ => false }
// after: bare-admin sessions are their own variant
match Actor::of(&parts) {
    Actor::TenantUser { id, .. } => owner == id,
    Actor::AdminUser { is_superuser, .. } => is_superuser,
    _ => false,
}
```

**A table the user may not view.** A test that expected 404 for a signed-in
user without `{table}.view` expects 403:

```rust
// before
assert_eq!(res.status(), StatusCode::NOT_FOUND);
// after
assert_eq!(res.status(), StatusCode::FORBIDDEN);
```

**SQLite durability.** To keep the old `fsync` on every commit:

```toml
[database]
sqlite_synchronous = "full"   # before 0.97.0 this was the default under WAL
```

**Per-process state on the prod tier.**

```toml
# before: the prod tier booted with a per-process lockout and a console mailer
# after: give it a shared cache and a real mailer
[cache]
backend = "redis"

[mail]
backend = "smtp"
```

**Queued emails.** Set `RUSTANGO_SECRET_KEY` (32+ bytes on prod) on every
worker and web pod before you deploy, and drain the email queue with the old
release first.

**JWT `iss` / `aud`.** A claims hook that set them now fails; set them in
config instead:

```rust
// before: a hook returned {"iss": …} in its map
config.extra_claims = Some(Arc::new(|_cx| {
    let mut m = serde_json::Map::new();
    m.insert("iss".into(), "https://api.example.com".into());
    m
}));
// after: the issuer is config, the hook keeps only your own claims
config.issuer = Some("https://api.example.com".into());
// or, on a JwtLifecycle / JwtBackend you build: .with_issuer("https://api.example.com")
```

```toml
# or in settings
[auth.jwt]
issuer = "https://api.example.com"
```

- **A template view `success_url` that is not a same-site path is read as a route name.** `CreateView`, `UpdateView` and `DeleteView` now refuse to mount on a name no `register_url!` holds, so an absolute URL (`https://…`) or a bare relative one (`thanks`) panics at router build. Use a `/…` path or register a name. On an update or delete a name may use only `{pk}` / `{id}`.

## 0.96.0

- **SSO provider rows have a `pages` column** (`SsoProvider`, `SharedSsoProvider`, `SsoSharedOverride`), and `SharedSsoProvider` a `central_callback` column. Run `makemigrations` and `migrate`; engine v2 runs the system steps `rustango_sso_provider_pages`, `rustango_sso_policy_pages`, `rustango_tenancy_sso_registry_pages` and `rustango_tenancy_sso_registry_central`. Until then every row is offered on every page. Struct literals need the fields (`..::new(..)` covers it); `ResolvedProvider` gains `label`, `sort_order` and `pages`, `SharedOverride` gains `pages`, `OAuth2Flow` gains `page`, `HandoffError` gains variants.
- A sign-in page is a `LoginPage`, not a string: `MemberAuthConfig::with_page(LoginPage::new("staff")?)`, and `list_providers` / `resolve_provider` / `redeem_app_code` take one. `SsoSignIn.identity` is an `Option` (none after a central sign-in). `HostError::IsCentralSso` is new.
- **`tenancy::sso` is gated on `tenancy` + `sso`, not `admin-sso`.** A build with `tenancy` and `sso` but no `admin-sso` now has the `SharedSsoProvider` model, so its registry gets the `rustango_shared_sso_providers` table on the next `migrate-registry` (engine v2: the `rustango_tenancy_sso_registry` step); boot waits for it.
- **A sign-in that lands on the tenant admin needs console access.** Without `auth.access_admin` (the default rule) a password or SSO sign-in to the admin makes no session and shows a refusal; it used to make one and answer 403 on every admin page. Sign-ins that land elsewhere (`next`, a landing rule, the tenant home) are unchanged. An SSO sign-in with no `next` lands on the admin, so give SSO users a role that holds `auth.access_admin`, or a landing rule to an app page.
- **Tenant users can turn on two-factor sign-in** (`totp`). Run `migrate`: engine v2 runs the new tenant step `rustango_tenancy_user_totp`. For an enrolled user HTTP Basic is refused (use an API key) and the JWT login needs `totp_code`. `auth_routes::LoginInput` and `RedeemInput` (`totp_code`) and `RouteConfig` (`account_totp_url`) gain fields; their struct literals need them. `POST /sso/redeem` answers `totp_required` for an enrolled user until the body carries `totp_code`.
- `TenantAdminBuilder::console_access(ConsoleAccess::..)` / `server::Builder::admin_console_access(..)` are new; `require_access_admin(bool)` stays as a shortcut for them. `AuthFailureReason::NoAccess` and `sso::policy::Refusal::NoConsoleAccess` are new variants.
- `Refusal` has a new variant, `SignupHook { token }` (rule `signup_hook`). `AdmitRequest` has a `tenant` field (with `tenancy`); set it with `.tenant(&slug)` when you call `admit` yourself.
- SSO sign-up with approval adds a `signup_approval` column to `rustango_sso_providers`, `rustango_sso_shared_overrides` and `rustango_shared_sso_providers`, and the table `rustango_sso_pending_signups`: run `migrate` (engine v2 runs `rustango_sso_signup_approval`, `rustango_tenancy_sso_pending_signups` and `rustango_tenancy_sso_signup_approval_registry`). Overrides refuse to load until the column exists. `Refusal::PendingApproval`, `SignupPolicy::approval`, `SharedOverride::approval` and the `signup_approval` fields are new; struct literals and exhaustive matches need them.
- **`Org` has a `login_generation` column** (default 0). Run `makemigrations` and `migrate`; engine v2 runs the new system step `rustango_tenancy_org_login_generation`. `Org` struct literals need the field.
- **`tenancy::authenticate_user(pool, &tenant, login, password)`** takes the tenant and returns `Option<Authenticated>`. Call `complete` on `Authenticated::Done`; for `NeedsCode` ask for the TOTP code and call `verify(pool, &client_ip, code)` first; its wrong codes count toward the tenant login lock.
- **`User` and `AdminUser` have a `joined_at` column.** Engine v2 runs the new system steps `rustango_auth_joined` and `rustango_admin_joined`: they set `joined_at = created_at` on existing rows, so every link that signs in today still does. The SSO stale-link check now reads `joined_at`. `User::joined_at` / `AdminUser::joined_at` are the column (for filters); the value is `joined()`. `Account` has a new public field.
- Engine v1 projects: `makemigrations` writes a step that adds `joined_at`; `migrate` copies `created_at` into existing rows there too. Commit the new file under `system/migrations`.
- `TenantPools::tenant_role_secret(s)` (Postgres only) are gone: use `TenantPools::login_secrets(LoginDeriver::new(current, previous))`, on any backend. A schema role refused at login is `LoginError::LoginRefused` or `LoginError::SecretMismatch`, no longer `Validation`.
- The login methods on `Dialect` (`create_login_sql`, `drop_login_sql`, `login_exists_sql`, `alter_login_password_sql`, `discard_old_password_sql`, `tenant_rights_sql`, `grant_database_sql`, `grant_in_database_sql`) are gone; `ServerAdmin` and `tenancy::logins` write login SQL now.
- A schema tenant role or PUBLIC that can create objects is `TenancyError::Login(LoginError::CanCreate { .. })`, no longer `Validation`.
- Schema tenant role set-up failures are `TenancyError::Login(LoginError::…)` (`Step`, `ExtraRights`, `LockBusy`), no longer `Validation`. When a role is set up (first pool, recreated schema, `ensure-tenant-roles`), its grants on other tenants' schemas are revoked; any other grant beyond its schema, siblings and extension schemas is refused as `ExtraRights` with the `REVOKE` to run. Dropping a role that owns objects is `LoginError::OwnsData`.
- `RunKind` has `AdoptLogin` and `RotateLogin`; `RunKind::ALL` has six entries.
- With a separate migrator, a tenant login that owns its database or objects the migrator cannot take is `TenancyError::Login(LoginError::OwnsItsDatabase | MigratorCannotOwn)`, no longer `Validation`. A shared app login's objects in other databases now stay its own.
- PostgreSQL 14 and older grant PUBLIC CREATE on `public`. A separate migrator now revokes it (and PUBLIC TEMP) in the tenant database where it may; a schema tenant under a non-superuser registry is refused with `LoginError::CanCreate` until the owner runs `REVOKE CREATE ON SCHEMA public FROM PUBLIC`.
- A purge whose tenant login still owns objects outside its dropped database stops at the login step with `LoginError::OwnsData`; give them another owner and purge again.
- `ConnectFault::LoginNotAllowed` is new: PostgreSQL `28000` and MySQL `1130` are no longer `AuthFailed`. A bad or missing tenant role secret is `TenancyError::Login(LoginError::Secret(_))`, no longer `Validation`.
- **A Postgres or MySQL `url_template` with no user now logs in as each tenant's derived login**, which `ensure-tenant-roles` makes; until then its pools give `LoginError::NotEnsured`. To keep one login for every tenant, put it in the template (`postgres://app:pw@host/{slug}`).
- **A URL that logs in as a derived (`rgo_t_`) login is parsed as a `TenantUrl`**: with `user`, `password`, `dbname`, `host`, `hostaddr`, `port` or `socket` in its query, or with no host, it is refused as `LoginError::BadUrl`. Shared and stored URLs are used as written, sockets included. `resolved_database_url` returns a derived login's password filled in: never log it.
- **`migrate` creates the job tables.** With `jobs-postgres`, `migrate` / `dbmigrate apply` / `migrate-tenants` create `rustango_jobs` and `rustango_jobs_failed` on the single database or each tenant (never the registry), and add the columns and indexes an older table lacks; rows are kept. The `ensure_table` call at boot can go; it still works.
- **A model on an m2m `through` table must be named in it.** `dbmigrate make` and `check` refuse `m2m(through = "post_tag")` (auto-created) when a model owns `post_tag`, and a `through` naming a model (`through = "PostTag"`). Write `through = PostTag`; the derive then checks the model at compile time (cascading FKs to this model's key and to the `to` table, `unique_together` over the link, defaults on extra columns, no soft delete or global scopes), and `make` / `check` check that `dst` references the target's primary key.
- **Switching a junction to a through model is refused on both engines** until the primary key is moved by hand; models.md has the per-database recipe. A project whose engine v2 `make` already wrote the bare junction for a modelled table hits the same refusal.
- **M2M `set` keeps unchanged rows.** It no longer deletes and re-inserts every link, so kept rows keep their `id` (no renumbering) and extra columns.
- `Model` has a new hidden associated const, `TABLE`, defaulted to `SCHEMA.table`; a hand-written impl must not override it with another value (naming such a model in `through` is a compile error).
- **`make --rebase` of a database-alias app needs the alias registered.** It reads that alias's ledger now; an unregistered alias is a usage error.
- `truncate` on a `schema = "…"` model now empties that table instead of returning `QualifiedTableUnsupported`; `truncate_cascade` still refuses it. `orm::audit::truncate_with_audit` takes the model's `ModelSchema` instead of its table name.
- Engine v1 `makemigrations` adds `<table>_<column>_idx` for each new uncovered foreign key, so a new file may carry a `CreateIndex` it did not before.
- `MigrateError::RollbackUnfinished` is new. A rollback recorded as stopped is refused until you settle it (finish it and delete its ledger and marker rows, or restore and `migrate --fake <name>`).
- `Builder::ledger` panics, and a run refuses, for a ledger name over 51 bytes (its `_v2_progress` table would pass 63).
- A schema-alias rule change on a database tenant whose names are all claimed is refused by that tenant's run, no longer by the fleet run before any tenant starts.
- **`make --fill` writes two files on PostgreSQL and MySQL.** The expand file adds the column with the fill as its default; the contract file drops it. Ship the contract file once no old code runs. A fill that is not a literal of the column's type (an expression, another column, a backslash in a string; on MySQL also a long string, JSON or `now()`) is refused: pass `--no-split` for the old one-step fill. SQLite-only projects keep the one-step fill. A fill on a nullable or defaulted column writes one file on every backend: the fill is a temporary default, ended in the same file. Applied files are not rewritten.
- A default dropped from a NOT NULL column in the models is now a contract op, so `make` puts it in the contract file.
- MySQL `alter_column` that only changes a literal default runs `ALTER COLUMN … SET/DROP DEFAULT` instead of `MODIFY COLUMN`. Dropping a nullable column's default now runs `SET DEFAULT NULL`: a MySQL database that ran an earlier 0.96 build's `DROP DEFAULT` on a nullable column refuses inserts that omit it (error 1364); repair it with `ALTER TABLE t ALTER COLUMN c SET DEFAULT NULL` (drift does not see it).
- Engine v2 refuses PostgreSQL before 11 and MySQL before 8.0.16 (`MigrateError::ServerTooOld`, new).
- **Library chains.** A `<app>/migrations/library.marker` marks a library's folder: `make`, `squash`, `rebase` and `merge` on it are refused, its files must match the marker, and `adopt` leaves its tables out of the checkpoint. `make` and `check` refuse to create a linked library's (`register_library!`) tables until its sync command has run; tables a project chain already holds stay there. `MV2-E034` now also covers a project file that changes a table a marker lists.
- Ledger rows of a linked library (`register_library!`) or a framework app with no files in this build (its folder deleted, a feature off) now only warn instead of refusing a run with pending files. A project app's deleted files still refuse.
- **A PostgreSQL tenant purge sets `ALLOW_CONNECTIONS false` on the database before the drop.** A failed drop sets it back as it was; after a crash in between, run the purge again. `ServerAdmin::drop_database` reports busy own sessions as the new `TenantDbError::Busy`, not `InUse`.
- **Schema tenant role set-up grants only on objects the running login may grant on.** Each login that makes tables in a tenant schema or its sibling schemas (the app beside a `[migrate]` login) now grants the role its own tables, now and later, on its first scoped or `ddl_pool` pool; tables it made before this release are covered then too. Sibling grants follow the same rule.
- **A declared engine is read from `config/`.** Engine checks, `server::Builder::migrate` included, read `[migrate] engine` from the `config/` beside the migrations dir: a fresh `engine = "v2"` project boots v2 instead of writing v1 files. An unloadable config there is now an engine error.
- **`JobQueue` is split into `JobRegistry` and `JobSink`.** A custom queue implements all three: `register` / `register_with` on `JobRegistry`, `dispatch` / `enqueue` / `dispatch_at` / `cancel` on `JobSink`, the rest on `JobQueue`. Code that calls `register` or `dispatch` on a concrete queue imports the trait that has the method (`use rustango::jobs::{JobRegistry as _, JobSink as _};`); a generic `Q: JobQueue` bound still reaches every method.
- **`rotate-tenant-password` is gone**, with `server_tenant::rotate_tenant_password`, `rotate_password_recorded`, `rotate_password_in_run`, `TenantProvisioner::rotate_password_in_run` and the console button. Run `ensure-tenant-roles --adopt --tenant <slug>` once per `--server` tenant to move it to its derived login, then rotate with `--rotate-generation` (one tenant) or `--rotate` (new `RUSTANGO_TENANT_ROLE_SECRET`, old value in `_PREVIOUS`; unset it and run `--discard-old` once every pod has rolled). Old `rotate_password` runs still show. `RunKind::ALL` has six kinds.
- **`--server` tenants get a derived login.** New ones log in as `rgo_t_…`, with the password derived from `RUSTANGO_TENANT_ROLE_SECRET` (required on the prod tier, same value on every pod), and their stored URL holds no password. Tenants made before keep their slug login until `ensure-tenant-roles --adopt`.
- `ensure-tenant-roles` now runs on every registry backend and also lists database tenants; it takes `--tenant`, `--check`, `--adopt`, `--rotate`, `--rotate-generation` and `--discard-old`. With `schema_tenant_roles` off it lists schema tenants as on the registry login instead of failing.
- **`register_with` closures take `(job, ctx)`.** Write `register_with(|job: WelcomeEmail, _ctx| async move { … })`.
- `JobDeadLetter` has a new `tenant` field with the `tenancy` feature.
- **Replace a per-tenant queue loop with `TenantJobs`.** Register the job types on `TenantJobs::new()`, pass it to `Cli::tenant_jobs` (or call `start(pools)` in a worker binary), and dispatch with `jobs.on(&tenant)`. A loop of `DatabaseJobQueue`s built on `scoped_pool` still works, but never sees new tenants, an edited `database_url` or `TenantPools::invalidate`.
- `with_tenant` / `for_each_tenant` hand an uncached tenant a pool that is not cached and is closed after the step; keep nothing from it past the closure.
- `with_tenant` / `for_each_tenant` no longer create a missing SQLite tenant file: that tenant is an error now. Nor do they set up a schema tenant's login role: a role missing its rights is `TenancyError::RoleNotReady` (new) until `ensure-tenant-roles` (or one request) sets it up. Tenant job workers wait on it the same way.
- In a worker or CLI binary, `with_tenant` and `for_each_tenant` now refuse a tenant parked by a failed migration (`TenancyError::Maintenance`), as the server does.

---

## 0.95.0
- **Admin colours come from `--rg-*` tokens.** The old `--color-*` names still exist as read-only aliases for one release; overriding them no longer restyles the admin. Override `--rg-brand` (or call `primary_color`) instead.
- **Brand CSS is one token.** `tenancy::branding::build_brand_css` / `build_op_brand_css` return `--rg-brand: #rrggbb;` (plus `--rg-on-brand` for a light colour), not the `--color-accent*` set.
- **The admin CSS is a file.** It loads from `<static_url>/theme.css` (plus `theme-override.css` when set) and `<static_url>/fonts/`. If `static_url` points at another host, serve those files there.
- **One theme for every built-in page.** The operator console uses the admin shell and its sign-in pages extend `_auth_base.html`. `_theme_tokens.html`, `_admin_styles.html` and `_op_styles.html` are empty hooks now; restyle through `[theme] css` instead. `Settings` has a new `theme` field, so struct literals need it.
- **Writes redirect with `?_notice=<code>`.** Tests that compare a create, save, delete or action `Location` exactly need the suffix.
- **New template names** in the admin: `_icons.html`, `_auth_base.html`, `forbidden.html`, `table_missing.html`. Pages fill the top bar's `breadcrumbs` (parent links only), `page_title`, `topbar_search` and `topbar_actions` blocks.
- **Admin form and detail labels are sentence case.** `launch_date` reads "Launch date" (a `verbose_name` still wins) on the form, the detail page and inline headers. Form rows are `.field` blocks in a `.form-grid`, not table rows; a `form.html` override that styled `.form-fieldset > table` needs new rules. Rows gain `note`, `optional`, `readonly`, `bool` and `span`; `extra` stays.
- **Admin home and sidebar fold the framework tables.** Models from the rustango crate (users, roles, audit, media…) sit under "Framework tables" after the project's apps; groups carry `framework` (and `fold_start` in the sidebar). `data-confirm` now opens the `#rg-confirm` dialog; set `data-confirm-label` for its button.
- **Admin totals stop at 10 000 rows.** Above `count_cap` (default 10 000) a list or the audit log shows "10,000+ rows", has no last page, and its facets have no counts. Raise it with `admin::Builder::count_cap(n)`.

- **Grant helpers name the grantor.** `grant_role_perm`, `revoke_role_perm`, `assign_role`, `remove_role`, `set_user_perm`, `clear_user_perm`, their `_for_model` forms and `assign_role_tx` / `remove_role_tx` take a `Grantor` first (after `tx`). Pass `Grantor::System` from app code, seeds and jobs; pass `Grantor::User(id)` when acting for a signed-in user, who then grants only codenames they hold and never to themselves.
- **Grant changes are audited.** The four grant models declare `audit(...)`, and the helpers write an audit row in their own transaction; `permissions::ensure_tables` also creates the audit table. New error variants: `TenancyError::GrantRefused` and `AdminError::GrantRefused { table, refusal }` (a 403, carrying the `GrantRefusal`).
- **The admin refuses grant escalation.** A non-superuser editing roles, role permissions, user roles or user permissions in the admin is held to the same rule, and cannot write them through inlines. Deleting or renaming a role is judged as revoking all its codenames. In the bare (non-tenant) admin only a superuser may change them.
- **Roles have a `managed` flag.** Run `makemigrations` and `migrate`: `rustango_roles` gets `managed`, false on existing rows. On engine v2, `migrate` runs the new system step `rustango_tenancy_role_managed`, which adds it. `create_role`, `get_or_create_role` and `create-role` make managed roles. `get_or_create_role` and SSO default, invite and mapped roles use a role by name only when it is managed; an unmanaged one with the name is refused with `GrantRefusal::Unmanaged` (SSO sign-in is refused too), never adopted. Existing roles are not adopted for you, since any admin user may have made one: after upgrading, adopt each role your seeds or SSO maps name with `manage adopt-role <tenant> <name>`, `permissions::adopt_role`, or by ticking Managed as a superuser in the admin. Only a superuser may create a managed role in the admin, rename or delete one, or change `managed` (`GrantRefusal::Managed`). `Role` has a new `managed` field, so struct literals need it.
- **The tenant admin needs `auth.access_admin`.** A signed-in non-superuser without it gets a 403. Grant it (directly or through a role) to everyone who uses the admin, or set `[admin] require_access_admin = false` / `require_access_admin(false)` to keep the old behaviour. SSO-provisioned users count too: map a role that holds it.
- **Unauthenticated MCP routers need a choice.** `mcp::router(pool)` and `mcp::tenant_router()` return `UnauthedMcpRouter`; add `.with_auth(McpAuth::signed_in())` (or `superuser()`, `permission(codename)`), `.with_custom_auth(layer, "what it checks")` for your own layer, or `.allow_unauthenticated("reason")` to get the `Router`. `secure_tenant_router*` are unchanged.
- **`Jwks` and SSO id_tokens accept EdDSA.** A key set with an Ed25519 `OKP` key now verifies its EdDSA tokens. Pin `Jwks::algorithms([..])` to keep the old set.
- `require_perm`, `permission_required` and `permission_required_or_403` take `impl Into<PermRule>` (a codename, a `String`, an array or a `PermRule`); a codename string still works. `RouterAuthExt` is sealed: only `Router` implements it. `jwks::Algorithm` has a new `EdDsa` variant.
- **Engine v1 is frozen for 1.x**: bug fixes only, new features land in engine v2. MariaDB projects stay on engine v1.
- **Engine v1 rollbacks over a drop are refused.** `downgrade`, `migrate <target>`, `unapply` and their `Builder` methods return `MigrateError::DataLoss` instead of re-creating a dropped table or column empty. Pass `--accept-data-loss` or `Builder::accept_data_loss(true)`.
- **Engine v1 records a partly applied migration.** A failed `"atomic": false` migration (or one MySQL committed part of) is recorded in `__rustango_migrations_unfinished`, and the next `migrate` refuses it with `MigrateError::Unfinished` instead of running its first operations again. Finish it by hand, then `migrate --fake <name>`. A non-atomic failure after its first operation is now `MigrateError::PartiallyApplied`.
- **Engine v1 checks columns before it records a migration over existing tables.** A squash over existing tables and `fake_initial` refuse with `MigrateError::DefinitionMismatch` when a column is missing or has another type or nullability.
- `MigrateError` has three new variants: `Unfinished`, `DataLoss` and `DefinitionMismatch`.
- `MigrateError::DataStep` is new: a failed data step returned `Validation` (exit 65) and now exits 1, with ledger error class `step` instead of `refused`.
- **`dbmigrate` exit codes.** `apply`, `down` and the fleet exit 75 when a SIGTERM, `--max-duration` or `max_batches_per_run` stops them with work pending (`--max-duration` exited 0 before), 69 for a lost or timed-out migrate lock and 65 for a refusal. A Job that treated any non-zero exit as fatal should rerun on 75. The codes reach the process only if `main` returns `rustango::manage::exit_code(&*e)`, as generated mains now do; one returning `ExitCode::FAILURE` still exits 1.
- **Boot refuses a missing migrations dir on an engine v2 database** (or with `[migrate] engine = "v2"`) instead of running engine v1. Ship the dir in the image. `[migrate] boot` and `[server] migrate_on_boot` together refuse boot; keep `[migrate] boot`. `Cli::migrate_on_boot` takes `impl Into<MigrateOnBoot>`; `true` / `false` still work.
- **A rolled-back row's heartbeat is read by boot waiters**: a `down` whose process hangs past `[migrate] boot_stale_after_secs` makes a booting replica exit, as a hung `apply` does.
- **`openapi` now enables axum.** `openapi_router` no longer needs `admin`; an app that used `openapi` alone gets axum in its build.
- **`Egress::check` bounds its DNS lookup.** The shared clients allow 10 s and an `HttpClient` its connect timeout; running out returns `TargetError::Dns("lookup timed out")` for OAuth2, SSO, webhook and S3 callers too.
- **Migrations refuse a transaction-mode pooler.** Behind PgBouncer in transaction mode, `migrate`, `dbmigrate` and boot migrations fail with the new `MigrateError::TransactionPooler` before taking the lock. Set `[migrate] database_url` (or `RUSTANGO__MIGRATE__DATABASE_URL`) to the server itself or a session-mode pool; the app keeps its pooled URL. Database-mode tenants migrate through their own stored URL, which must not go through such a pooler.
- **MySQL: the migrate lock's session idles out after 60 s.** It was a year. A live run checks the session every 2 s, so only a client that went silent loses it.
- **`F::Now` on PostgreSQL is the statement's time.** It emits `statement_timestamp()` instead of `NOW()`, so inside a transaction each statement gets its own time, as on MySQL and SQLite.
- **`Scheduler` `Handle::shutdown` now waits.** It waits for running jobs up to `Scheduler::shutdown_grace` (default 10 s) and releases their `once_per_period` locks. A process that exited right after calling it now takes up to that long.
- **A second `RequestIdLayer` reuses the first one's id.** `Cli` and `server::Builder` already mount the layer, so an app layer added under them now gets the same id in the handler, the log span and the `X-Request-Id` header (before, the header carried a different one). To change the mounted layer, for example `RequestIdLayer::always_generate()`, use `Cli::request_id(..)` / `Builder::request_id(..)` instead of adding a second layer.
- **Job tables must be in the connection's own schema.** On Postgres a queue, `reclaim_stuck_jobs` and `purge_failed_jobs` no longer use a `rustango_jobs` or `rustango_jobs_failed` found later on the search path (for example `public` under a schema tenant); they return `JobError::TableMissing`. Run `ensure_table` on each tenant's DDL pool. `reclaim_stuck_jobs` and `purge_failed_jobs` now return `JobError` (was `ExecError`); the driver error is `JobError::Store`.
- **`Lockout::record_failure_by_id`, `is_locked_by_id` and `clear_by_id` are gone.** Use `record_failure_for` / `is_locked_for` / `clear_for` with `UserAccount::Tenant(tenant, UserId::new(id))` in a tenancy app, or `UserAccount::Global(UserId::new(id))`. `Global` keeps the old `uid:<id>` keys; tenant users start with a clean count.
- **Rate-limit buckets of a user, API key, header or custom key are per tenant.** With `tenancy` they no longer share a count across tenants, and in-flight counts start over once after the upgrade.
- **Schema aliases refuse more.** A rule whose per-tenant template renders a name its own pattern matches (`tenant_(?P<s>.+)` with `tenant_{s}_dw`) now refuses that tenant's aliased queries, and a template with two captures side by side (`{a}{b}`) is refused at startup: put fixed text the pattern cannot match in between. `create-tenant` refuses an own name an existing tenant's rule renders. ORM writes to a model on a shared name fail with `SchemaAliasError::SharedReadOnly` (a new variant), and engine v1 refuses a managed model on a shared name or an FK into one. On Postgres a schema tenant's login gets only the siblings claimed for it, so run `migrate-tenants` once after upgrading to claim existing names. On MySQL two tenants may no longer claim one database name on two spellings of a host, or on two servers.
- **Schema-mode tenancy: a `tenant` file's `create_extension` is refused** by `migrate` and tenant provisioning when the extension is not already in the `extensions` schema (it would land in one tenant's schema). Move the op into an `every_database` file. A `schema` other than `extensions` on such an op is refused too. Database-mode tenants and single-database projects are unchanged.
- **Configured databases now run in `depends_on` order.** A project whose `database` files depend on each other across two aliases both ways no longer loads; move one file so the dependency goes one way. `apply --database <alias>` refuses a file whose dependency on another alias is pending.
- **`on_fresh: "skip"` now applies to every fresh install**, not only the fleet's fast path. A step marked so no longer runs when `dbmigrate apply` installs an empty database.
- **The database job queue reclaims stuck rows by default.** A started `PgJobQueue` unlocks rows locked longer than 5 minutes, so a killed worker's job runs again: jobs run at least once, so key a job's own writes on `(ctx.id(), ctx.attempt())`. Each queue frees only its own rows. Keep the old behaviour with `.no_reclaim()`.
- **Dead jobs are kept in `rustango_jobs_failed`.** Run `PgJobQueue::ensure_table` (with DDL rights) after upgrading to create it, or add it to your own migration (DDL in `docs/jobs.md`); until then the queue refuses to dispatch or run jobs with `JobError::TableMissing`. The dead-letter callback now runs at most once, after the move. Delete old rows with `PgJobQueue::purge_failed_jobs`.
- **`JobError` has two new variants**, `TableMissing { table }` and `Store(ExecError)`, for a missing job table and a failed queue read or write. It is `#[non_exhaustive]`, so only matches that listed every variant change.
- **A job dispatch fails when the queue cannot read its table's columns** (or the table is missing), instead of queueing the job without its context.
- **`dbmigrate apply <app>:<id>` no longer runs other databases' pending files.** With a target on a `database` alias, the default database and the other aliases keep their pending files; run a plain `dbmigrate apply` for them. A target of another database than `--database` names is refused.
- **Migrations v2: `make` may write a `create_extension citext` file.** A project with case-insensitive fields and Postgres in its backends gets one `every_database` file on the next `make`, even with no model change. It runs `CREATE EXTENSION IF NOT EXISTS`, so databases that have `citext` see no change. `check --drift` now also fails when an extension the migrations create is missing on Postgres (or, on the registry, sits outside `extensions`). Commit the new file: until then `make --check` fails in CI.
- **Migrations v2: squash checkpoints written before 0.95.0 dropped stateless `raw_sql`** (triggers, functions, views). A fresh install from such a checkpoint lacks them; their extensions are now installed from the checkpoint's state, without any `schema` the original op named. Check those checkpoints, or squash again from the original files. `squash` now refuses a range where a later op renames, drops or moves a table or column, or adds an expression, after a kept `raw_sql`.
- **Migrations v2: a `raw_sql` with a non-empty `state` is folded into the squash state.** Its SQL does not run on a fresh install, so anything it did beyond its `state` is lost; split such SQL into a stateless `raw_sql`.
- **Migrations give up on a held lock after 5 s.** Every migration statement, in both engines, now fails with `MigrateError::TableLocked` when another session holds its table longer than `[migrate] table_lock_timeout_secs` (5 s). Retry when the lock is gone, or raise the setting or pass `--table-lock-timeout <secs>`; embedded runs use `with_table_lock_timeout`.
- **One index, CHECK or EXCLUDE name, one definition.** `makemigrations`, `dbmigrate make` and `check` refuse two models declaring the same name differently with `MigrateError::NameClash`; before, one was kept and the other never migrated. A CHECK name on two tables is refused too. Rename one of them. `MigrateError` has two new variants (`TableLocked`, `NameClash`).
- **`assign_role_tx` and `remove_role_tx` return `TenancyError`.** They returned `ExecError`; now they match every other permission function. A caller that matched `ExecError` reads it from `TenancyError::Exec`.
- **`AzureConfig` has two new fields**, `identity` and `token_url` (Entra ID). It is `#[non_exhaustive]`, so `AzureConfig::new` keeps working; set them with `AzureConfig::entra(..)` and `.token_url(..)`.
- **`RouterAuthExt` has a new method, `resolve_subject`.** Only a type of your own that implements the trait needs to add it.
- **ViewSet serializer fields may render scoped tables.** A `nested` / `many` / `slug` field onto a table with a queryset scope now mounts, and its loaded rows go through that scope; only a `"view"` hook still panics at mount. `ModelSerializer` gained default methods (`from_model_in`, `to_value_in`, `uses_context`), which a hand-written impl inherits.
- **ViewSet serializers: `nested(strict)` renders `null`, `requires_perm` gates writes.** A ViewSet no longer panics on a `nested(strict)` field whose row is not loaded (hidden by its scope, or not selected); it renders `null`. A `prefetch_related` over a serializer with a `nested(strict)` field panics at mount. A create, update or partial update sending a `requires_perm` field without the codename is a 403.
- **The tenant admin needs an auth choice.** `TenantAdminBuilder::new(..).build()` without `with_session` no longer compiles. Add `.with_session(secret)`, or `.without_auth("demo only")` to keep an admin with no login; the reason is logged at boot. `server::Builder` and `Cli` already add the session.
- **`HeaderResolver` needs an allow list on prod.** With `RUSTANGO_ENV=prod`, a bare resolver on `Builder::header_resolver` / `Cli::tenant_header` fails boot with `TenancyError::OpenHeaderResolver`. Add `.allow_only(["acme", ..])`, or `.allow_any_tenant("API keys are tenant-scoped")`. Dev and test tiers are unchanged.
- **An open `HeaderResolver` also panics in `ChainResolver::push` and `TenantAdminBuilder::build` on prod.** Add `.allow_only(..)` or `.allow_any_tenant(..)` as above. A resolver that wraps another should forward the new `OrgResolver::check_boot`.
- **`Jwks` needs an audience.** `Jwks::decode` with a `Validation` that has no `.audience(..)` returns `JwtError::AudienceRequired` (a new variant). Add the audience your provider puts in `aud`.
- **A tenant ViewSet refuses a principal with no tenant.** An auth layer that sets `AuthenticatedUser` or `Principal` without a `TenantSlug` now gets 403 on a tenant route, not a warning; `resolve_subject` sets no subject for it. Bind the tenant (`Principal::tenant`, or insert the `TenantSlug`), or use `require_auth`.
- **The agent skill tables are admin-only.** `ViewSet::for_model` and the template views panic at mount on `rustango_agent_skills`, `rustango_agent_skill_tools`, `rustango_agent_skill_permissions` and `rustango_agent_skill_resources`; the admin still serves them.
- **`require_bearer` refuses another tenant's outer binding.** A `TenantSlug` an outer layer set for another tenant than the routed one is a 403, as under `require_auth`.
- **`MediaPerms` reads the routed tenant's grants.** Under a tenant context the pool given to `MediaPerms::new` / `from_manager` is no longer read for grants; it still is with no tenant context.
- **ViewSets read JSON bodies only.** Create, update and partial update answer 415 to urlencoded, multipart, `text/plain` or no `Content-Type`. Send `application/json`, or call `.accept_forms()` (`#[viewset(.., accept_forms)]`) to read urlencoded again; with cookie or Basic auth add a CSRF layer too.
- **`HttpClient` follows no redirects.** A 3xx now comes back to you. Call `HttpClientBuilder::redirects(n)` to follow up to `n`; once a chain reaches another scheme, host or port, no later hop carries your `default_header` or per-request headers. An https to http hop, or a 307/308 that would resend a body to another origin, comes back as the 3xx. A client wrapped with `FromReqwest` keeps its own redirect policy, so turn it off there. `HealthRouter::http_probe` counts a 3xx as up.
- **The grant tables are admin-only.** `ViewSet::for_model` and the template views panic at mount on `rustango_permissions`, `rustango_roles`, `rustango_role_permissions`, `rustango_user_roles` and `rustango_user_permissions`; the admin still serves them. Serve them from your own handler instead.
- **`SsoProvider`, `SsoSharedOverride` and `ProviderButton` are `#[non_exhaustive]`.** Replace struct literals with `SsoProvider::new(slug, kind, client_id, client_secret)` / `SsoSharedOverride::new(shared_slug)` / `ProviderButton::new(slug, label, login_url)` and set the other public fields after.
- **Password logins go through the hasher chain.** `Argon2idHasher` now claims every argon2 variant (`$argon2i$`, `$argon2d$` too) and flags non-argon2id ones for rehash. A chain given to `configure_password_hashers` must start with an argon2id hasher, or the call panics.
- **Security stores use the shared cache.** With `[cache] backend = "redis"` (the `Cli` now connects it at `runserver`) or `cache::configure_shared(cache)`, the default account lockout, login limits, `RateLimitLayer` and HMAC nonce store count there. `RateLimitLayer` then counts in fixed windows of its refill period, and `HmacAuthLayer` without `.nonce_store` refuses replays. The per-process warning moved from the first login to boot.
- **Permission checks read once per request.** ViewSet, template-view, `require_perm` and `permission_required` checks in one request share one read of the caller's codenames, so a grant changed during the request applies from the next one.
- **Permission codenames compare exactly on every backend.** `has_perm`, `user_permissions` and every gate share one read, and a codename matches only in the same case. On MySQL a grant or denial spelled in other case used to match through the collation; now it does not. Keep each codename in one spelling.
- **Soft-deleted rows are hidden by default.** On a `#[rustango(soft_delete)]` model every queryset and the `Model` shortcuts on one (`all`, `find`, `count`, `exists`, aggregates, bulk `update` / `delete`, `destroy`, `delete_where`, reverse relations, `where_has`) skip rows whose soft-delete column is set. For the old behaviour, add `.with_trashed()` (or `.without_global_scope("soft_delete")`); `Model::with_trashed(&pool)` returns every row. `fresh`, `refresh_from_db`, `save`, `delete`, `increment`, a forward `ForeignKey::get` and `select_related` still see soft-deleted rows. `active` / `with_trashed` / `only_trashed` no longer stack: the last call wins. A model that declared its own `deleted_at IS NULL` scope can drop it.

- **A find-or-create refuses a soft-deleted match.** `get_or_create`, `first_or_create`, `update_or_create`, their `_tx` forms and `find_or_insert` return `ExecError::SoftDeleted` (a new variant) when no live row but a soft-deleted one matches, and write nothing. Restore the row, or pass `qs.with_trashed()` to get it back as found.

- **`DefaultTenantDb` and the default `DB` parameter are gone.** `Tenant`, `TenantContext`, `TenantPools`, `TenantConn`, `TenantAdminBuilder` and `Builder` no longer default to Postgres (else SQLite, else MySQL), so enabling `postgres` in one crate cannot change what `Tenant` means in another. Name the backend, or take the backend-free `TenantScope`:
  ```rust
  // before
  async fn handler(mut t: Tenant) -> .. {}
  fn pools() -> Arc<TenantPools> { .. }
  // after
  async fn handler(mut t: Tenant<sqlx::Postgres>) -> .. {}   // or Sqlite / MySql
  fn pools() -> Arc<TenantPools<sqlx::Postgres>> { .. }
  ```
  `TenantPools::new(pool)`, `TenantContext { .. }` and `Builder::from_env()` still infer the backend. `rustango::tenancy::DefaultTenantDb` is removed: use the backend type. Adding a default back later is additive; removing one after 1.0 would be a major change.
- **Strict ORM flavour: some parameters became traits.** Code that passes a string keeps building. `order_by` / `reorder` (queryset and aggregate) take `impl IntoOrderBy`: `&[(&str, bool)]`, `&[..; N]`, `&Vec`, `&&[..]`, `&Box<[..]>` and `&Cow<[..]>` of those pairs still work; any other type that only derefs to the slice (`&mut Vec`, `&Rc<[..]>`) needs `.as_slice()` or `&*x`. A window's `order_by` takes `impl IntoWindowOrder`: `&[..]`, `&[..; N]` or `&Vec` of `(&'static str, bool)`; pass anything else as `.as_slice()`. `select_related` takes `impl RelatedField<T>` (`&str`, `String`, `&String`, `Box<str>` or `Cow<str>`); from a generic `impl Into<String>`, pass `x.into()` as a `String`. `set_expr`, `eq_expr` and the other `*_expr`, and `order_by_expr` take `impl IntoModelExpr<M>` instead of `impl Into<Expr>`: `F`, `Expr`, literals, `case()` and window builders still work; wrap your own `Into<Expr>` type in `Expr::from(..)`. The aggregate and window column arguments take `impl ColumnRef`; `group_by` and the queryset `sum` / `avg` / `min` / `max` take `impl ColumnOf` (`&str`, `&String`, `&Box<str>`, `&Cow<str>` or a typed column); `fetch_with_prefetch*` takes `impl ForeignKeyOf<C, P>`.
- **`ForeignKey` is a struct, not an enum.** Old → new, no alias:
  - `ForeignKey::Unloaded(k)` / `ForeignKey::unloaded(k)` → `ForeignKey::new(k)` (or `k.into()`).
  - `ForeignKey::loaded(k, row)` → `ForeignKey::from_parent(row)?`: the key comes from the row; an unsaved row (or a NULL target column) is `Err(UnsavedRow)`, which converts into `ExecError`.
  - `fk.pk()` → `*fk.key()` (or `fk.key().clone()`); `fk.pk_ref()` → `fk.key()`; `into_key()` is new.
  - `match fk { Unloaded(k) => .., Loaded { value, .. } => .. }` → `match fk.value() { Some(v) => .., None => fk.key() }`.
  - `#[rustango(on = "code")] f: ForeignKey<T, String>` → `f: ForeignKey<T, String, rustango::col!(T::code)>`. Name the Rust field, not the SQL column. `on` stays for raw `fk = "table"` fields. The schema is unchanged, so no migration.
  - `ExecError::AmbiguousForeignKeyTarget` is removed: every FK names its column now.
  - Your own impls over `ForeignKey<T, K>` must add the third parameter: `impl<T, K, On> MyTrait for ForeignKey<T, K, On>`.
  - `col!` names only a `primary_key` or `unique` field; a FK to any other column no longer compiles. Mark the target column `unique`.
- **`==` on a `ForeignKey` compares keys only (silent).** A loaded and an unloaded FK to one row are now equal, and so are models deriving `PartialEq` / `Hash` that hold them. Assert `is_loaded()` or `value()` where a test relied on the old difference.
- A FK key type must be its target column's type: `ForeignKey<User, String>` to an `i64` primary key, or the default `ForeignKey<T>` (`i64`) to an `i32` primary key, no longer compiles; write `ForeignKey<T, i32>`. MySQL refuses a FK between integer widths anyway. A target model without a primary key needs `col!`.
- `UnsavedRow` and `ExecError::UnsavedRow` have a new `column` field (`""` for the primary key).
- `ForeignKey::default()` stays (key `K::default()`, unloaded) for `#[derive(Serializer)]`; it points at nothing.
- **`#[derive(Model)]` needs no backend feature in your crate.** A `postgres = ["rustango/postgres"]` feature may go; keeping it as a backend switch is harmless.
- `tri_dialect_test!` now emits a backend's tests whenever rustango has that backend, whatever your crate's features; one with no database URL skips.
- **Pool last, everywhere in `rustango::sql`.** `insert_pool`, `update_pool`, `delete_pool`, `count_rows_pool`, `bulk_insert_pool`, `bulk_update_pool`, `select_rows_pool`, `select_one_row_pool`, `fetch_aggregate_pool`, `fetch_dates_pool`, `explain_pool`, `raw_execute_pool`, `run_ddl_idempotent`, `truncate`, `select_rows_as_json`, the `fetch_values_*` helpers, and the `_tx` / `_on` forms now take the pool, transaction or executor as the last argument: `raw_execute_pool(sql, binds, &pool)`, `insert_tx(&query, &mut tx)`. `atomic(pool, |tx| ..)` keeps its closure last.
- **More `_pool` suffixes dropped (no alias).** The pool is the bare name; `_on` / `_tx` stay the executor forms. Old → new:
  - `auth::permissions`: `ensure_tables_pool`, `has_perm_pool`, `create_role_pool`, `get_or_create_role_pool`, `has_any_perm_pool`, `has_all_perms_pool`, `user_roles_pool`, `grant_role_perm_pool`, `revoke_role_perm_pool`, `assign_role_pool`, `remove_role_pool`, `set_user_perm_pool`, `clear_user_perm_pool`, `user_roles_qs_pool`, `user_permissions_pool`, `auto_create_permissions_pool`, `seed_reserved_codename_pool`, and `*_for_model_pool` (`has_perm_for_model`, `grant_role_perm_for_model`, `revoke_role_perm_for_model`, `set_user_perm_for_model`, `clear_user_perm_for_model`): drop `_pool`.
  - `tenancy::agents`: every `*_pool` (`create_agent_pool`, `rotate_agent_secret_pool`, `list_agents_pool`, `authenticate_agent_pool`, `authenticate_agent_by_prefix_pool`, `create_skill_pool`, `list_skills_pool`, `grant_skill_pool`, `revoke_skill_pool`, `resolve_agent_grants_pool`, `map_skill_to_permission_pool`, `unmap_skill_from_permission_pool`, `resolve_user_agent_grants_pool`, `create_user_key_pool`, `list_user_keys_pool`, `revoke_user_key_pool`, `delete_user_keys_pool`, `agent_auth_state_pool`, `agent_owner_is_active_pool`, `agent_token_still_valid_pool`, `add_skill_resource_pool`, `skills_by_codenames_pool`, `resources_for_skills_pool`): drop `_pool`.
  - `migrate`: `apply_all_pool`, `drop_all_pool`, `ensure_ledger_pool`, `applied_set_pool`, `migrate_pool`, `migrate_to_pool`, `downgrade_pool`, `unapply_pool`, `unapply_force_pool`, `migrate_dry_run_pool`, `migrate_embedded_pool` drop `_pool`; `migrate_pool_with_ledger` / `migrate_pool_with_progress` / `migrate_pool_with_ledger_fake_initial` / `migrate_pool_with_ledger_fake_initial_with_progress`, `migrate_to_pool_with_ledger`, `downgrade_pool_with_ledger`, `unapply_pool_with_ledger`, `unapply_force_pool_with_ledger`, `migrate_dry_run_pool_with_ledger`, `migrate_embedded_pool_with_ledger`, `ensure_ledger_pool_with_ledger`, `applied_set_pool_with_ledger` become `*_with_ledger` / `*_with_progress` the same way (`migrate_with_ledger`, ...).
  - `i18n::db`: `ensure_table_pool`, `all_pool`, `upsert_pool`, `seed_from_translator_pool`, `delete_key_pool`, `refresh_overrides_pool` drop `_pool`.
  - `jobs::pg::PgJobQueue`: `with_workers_pool`, `new_pool`, `ensure_table_pool`, `reclaim_stuck_jobs_pool` are now `with_workers`, `new`, `ensure_table`, `reclaim_stuck_jobs`. The old Postgres-typed `with_workers(PgPool, ..)`, `new(PgPool)`, `ensure_table(&PgPool)` and `reclaim_stuck_jobs(&PgPool, ..)` are gone: `with_workers` and `new` take anything `Into<Pool>` (so a `PgPool` still works), and `ensure_table` / `reclaim_stuck_jobs` take `&Pool` (`&Pool::Postgres(pg.clone())`).
  - `tenancy::{authenticate_user_pool, authenticate_operator_pool, ensure_api_keys_table_pool}`, `auth::flows::{confirm_password_reset_pool, confirm_password_reset_pool_into}`, `forms::PreparedSave::commit_pool`: drop `_pool` (`confirm_password_reset_into`).
  - `core::tenant::BackendKind::of_pool(&pool)` → `BackendKind::of(&pool)`.
  - Kept: `explain_pool` and the other low-level `sql` functions (`insert_pool`, `select_rows_pool`, ...) and `transaction_pool` (a `_pool` / `_tx` pair), `TenantPools::{registry_pool, ddl_pool, scoped_pool}`, `tenancy::migrate_registry_pool` (its bare name takes `&TenantPools`), `ListView::tenant_action_pool` (its bare name takes a Postgres-connection handler), `Command::tenant_pool` (the tenant's pool, not a variant of `tenant()`), `testkit::matrix::sqlite_file_pool` and `from_pool` constructors.
- `QuerySet::explain_on(options, executor)` takes the executor last (was `explain_on(executor, options)`). `sql::fetch_with_prefetch_related_on(parents, relation, executor)` is new.
- One name per `QuerySet` behaviour, no alias: `lock_for_update()` → `select_for_update()`, `in_random_order()` → `order_random()`, `take(n)` → `limit(n)`, `skip(n)` → `offset(n)`, `replace_order_by(..)` → `reorder(..)`.
- `VersionStrategy` has a new variant `Defaulted`, built with `VersionStrategy::or_default("v1")`. A `Query` version is now percent-decoded (`?version=v%32` reads `v2`); `+` reads as a space.
- `save_if(column, expected, &pool)` and `save_if_on(column, expected, executor)` take the pool last and return `SaveIf::Saved` / `SaveIf::Stale` (was `1` / `0`): `if post.save_if(Post::updated_at, read, &pool).await?.is_saved() { .. }`.
- Renamed, no alias: `Model::bulk_upsert_pool` → `bulk_upsert`, `bulk_insert_or_ignore_pool` → `bulk_insert_or_ignore`, `sql::fetch_with_prefetch_pool` → `fetch_with_prefetch`, `UpdaterPool::execute_pool` → `execute`, `ForeignKey::get_pool` → `get`, `orm::audit::{ensure_table_pool, fetch_for_entity_pool, cleanup_older_than_pool, cleanup_keep_last_n_pool}` and `orm::fixtures::{load_all_pool, Fixture::load_into_pool}` lose the suffix. `check_unique_together_pool(&pool, schema, values, pk)` → `check_unique_together(schema, values, pk, &pool)`; it also takes an open `&mut PoolTx`.
- `JwtBackend::new(key)` and `JwtLifecycle::new(key)` take a `SessionSecret`: wrap bytes with `SessionSecret::try_from(bytes)?` (or `from_b64`). `member_auth::mint_cookie` returns `Result<String, UnsavedRow>`. A JWT key under 32 bytes is `JwtError::WeakKey` (was `Decode`).
- Passkeys require user verification by default. Pass the policy the options sent as the last argument of `verify_registration` / `verify_authentication`; `.require(..)` on the outcome is gone. Options built with `new` (and the `*_options_json` helpers) now ask for `required`: pass `UserVerification::Preferred` to both for touch-only keys.
- TOTP: build a `TotpSecret` with `TryFrom<Vec<u8>>` (`.0` is private; read `as_bytes()`), and pass a `TotpConfig` (`TotpConfig::default()` is 30 s / 6 digits / window 1) instead of `step, digits, window`: `verify(&secret, code, cfg)`, `otpauth_url(issuer, account, &secret, cfg)`.
- `api_keys::generate_key()` returns `NewApiKey`: write `let key = generate_key()?;` and read `key.token`, `key.prefix`, `key.hash`.
- `ApiVersion`'s field is private and `as_str()` returns `Option<&str>`: match `Some("v1")`, and `None` where you matched `""`.
- `login_required`, `user_passes_test`, `superuser_required`, `active_required` and `permission_required` take `impl Into<LoginRequiredConfig>`: a `&str` / `String` login URL still works, and a config sets the redirect field.
- `tenancy::password` is crate-private: use `auth::passwords` (`hash`, `verify`, `*_async`, and `generate`). Its errors are `PasswordError`, not `TenancyError`.
- `migrate::migrate_embedded_v2(pool, folders)` takes a slice of folders and returns `EmbeddedReport` (was one folder and `Vec<String>`): write `migrate_embedded_v2(&pool, &[EMBEDDED])` and read `report.applied`. It now runs the framework system chain first.
- `admin::Builder::build()` and `admin::router()` panic when a model's `fieldsets` leave out a NOT NULL column with no default (a natural primary key included). Add the column to a fieldset, give it a default, make it nullable, or mark the table `read_only`.
- `tenancy::create_api_key` takes a `UserId`, as the permission API does: pass `UserId::new(id)` or `user.user_id()?` instead of a raw `i64`.
- **The old paths kept since 0.80.0 are removed.** Every root module the 0.80.0 regroup moved (`rustango::cors`, `rustango::jwt`, `rustango::test_client`, ...), `tenancy::{Org, TenantSlug, User, Principal, has_perm_pool, ...}`, `tenancy::{permissions, principal, request_tenant}`, `admin::object_permissions`, and `migrate::manage` no longer resolve. [Module moves in 0.80.0](#module-moves-in-0800) lists each old path and its new one; fix them with a find-and-replace.
- Also removed: `auth::oauth2::ClientConfig` (use `http::reqwest::ClientConfig`) and `TenantPool::pool()` (use `TenantPools::acquire` or `scoped_pool`). Tracing targets keep their old names.
- JWTs with no `iat` are refused: every `JwtLifecycle` token issued before 0.95.0 (access, refresh and MCP agent tokens) and `JwtBackend` tokens from before 0.61.8. Clients log in again; a refresh with an old refresh token gets a 401.
- `auth::User` and `admin::AdminUser` are `#[non_exhaustive]`, so struct literals (also `User { .., ..testkit::user() }`) no longer compile: write `let mut u = User::new(username, password_hash);` (or `AdminUser::new`, or `testkit::user()`) and assign the fields you need. Patterns on them need `..`.
- `rustango_users.email` and `rustango_admin_users.email` (nullable, unique) now exist in every build. Builds without `sso` / `admin-sso` add them on the next `migrate`, through the framework's system chain; nothing to write.
- `JwtLifecycle::issue_pair_with` / `issue_access_with` / `refresh_with` refuse custom claims named `iat`, `tenant`, `org_id`, `kind`, `pwf`, `sat` or `fam`. Use `issue_pair_for_tenant` / `issue_access_for_tenant` for a tenant-bound token. `JwtClaims` has a new `iat` field: add it to struct literals.
- `JwtLifecycle::refresh_with` now keeps the old token's framework claims (`tenant`, `org_id`, `kind`, `pwf`, `sat`, `fam`); pass only your own. To mint a pair right after a logout-all, use `issue_pair_for_user` / `issue_pair_for_tenant_user`. `JwtIssueError` has a new `Unsaved` variant.
- `POST /api/auth/refresh` can answer 503 with `Retry-After` when the JTI store fails: retry with the same refresh token.
- **More public structs are `#[non_exhaustive]`**: their struct literals no longer compile outside rustango. Build with the constructor, then assign the public fields; patterns need `..`.
  - Registry models: `Operator::new(username, password_hash)`, `OrgHost::new(org_id, hostname)`, `TenantDatabase::new(org_slug, server_name, database_name)`, `UsedJti::new(jti, exp)`, `SharedSsoProvider::new(slug, kind, client_id, client_secret)`; `DbServer`, `OperatorTotp`, `ProvisioningRun` and `ProvisioningEvent` (built by the framework).
  - Migration snapshots: `SchemaSnapshot::new(tables)`, `IndexSnapshot::new(name, table, columns)`; `FieldSnapshot`, `RelationSnapshot`, `CheckSnapshot`, `CompositeFkSnapshot`, `ExclusionSnapshot`, `M2MTableSnapshot` (read or deserialize them).
  - Query IR: `Join::inner(target, alias, on)` / `Join::left` / `Join::new(.., kind, on)` plus `.with_project(cols)`, `SubqueryJoin::new`, `SearchClause::new(columns, query)`, `ColumnFilter::new(column, op, rhs)`, `CompoundBranch::new(op, query)`, `OrderClause::new(column, desc)`, `CaseBranch::new(condition, then)`, `WindowFrame::rows(start, end)` / `range` / `new`, `WindowExpr::new(kind, args)`; `CtFilter`.
  - REST: `ApiError` (`ApiError::new`), every OpenAPI struct (`Info::new`, `Server::new`, `Tag::new`, `License::new`, `Contact::default()`, `MediaType::new`, `Header::new`, the `Schema` / `Parameter` / `Operation` / `PathItem` / `Response` builders) and the `ParameterIn` enum.
  - Auth: `NormalizedUser::new(provider, provider_user_id)`, `TokenResponse::new(access_token)`, `JwtClaims`.
- Struct variants are `#[non_exhaustive]`, so patterns on them need `..`: every struct variant of `ExecError` and `SqlError`, `PoolError::FeatureNotEnabled`, `MigrationEvent`, `Outcome::RanPartial`, `MigrateError::PartiallyApplied` and `TenantMigrationEvent`.
- More `#[non_exhaustive]` types, with constructors: `TenantContext::new(pools, resolver, session_secret, operator_secret)`, `WebhookState::new(config, provisioner)`, `audit::PendingEntry::new(table, pk, operation, source, changes)` (pass `audit::current_source()` for the ambient source), `ConflictClause::do_update(target, update_columns)`, `AgentSkill::new(codename, name)`, `AgentSkillTool::new`, `AgentGrant::new`, `AgentSkillPermission::new`, `AgentSkillResource::new`. Also `Preflight` (`Preflight::default()` / `read_only()`), the three resolvers (`new`), `TenantSweep`, `TenantHost`, `ProvisionPayload`, `Agent`, `AgentSecret`, and the struct variants of `QueryError` and `ConflictClause::DoUpdate`.
- **Typed errors replace message text.** The `Display` text is unchanged unless noted.
  - Engine v2 load errors and refusals are `MigrateError::V2 { code, at, msg }`, with the stable code as `migrate::v2::Code` (`code.as_str()` is `MV2-E…`); a planned stop is `MigrateError::Stopped(why)`. Both were `Validation`.
  - `TenancyError::SchemaModeUnsupported { slug }`, `MissingDatabaseUrl { slug }`, `BackendMismatch { slug, org, serving }` and `BadOrgRow(row)` were `Validation`; their wording changed.
  - `SqlError`: operators are `OpNotSupportedInDialect` (`OperatorNotSupportedInDialect` is gone); `RETURNING` on MySQL, multi-statement writes on a raw executor, `set_config` and other statement shapes are `FeatureNotSupportedInDialect { feature, dialect }`; `AggregateNotSupported` merged into `AggregateNotSupportedInDialect`; `DialectQueryCompilationNotImplemented` is removed.
  - `PoolError::Connect` holds the `ConnectDiagnosis` (was a `String`): branch on `d.fault`.
  - `JtiStore::is_used` / `mark_used` / `any_used` return `Result<bool, JtiStoreError>`: wrap answers in `Ok` and return `Err(JtiStoreError::new(e))` on a backend failure, which refuses the token. A full `InMemoryJtiStore` returns `Err`. `HandoffError::StoreUnavailable` is new (answered 503).
  - The permission API passes executor errors through as `TenancyError::Exec(..)`; they were `TenancyError::Driver` with a `Protocol` message.
  - Check "no row" with `ExecError::is_not_found()`, not by matching `Driver(RowNotFound)`.
- **The operator console has one builder.** `router(registry, secret)` → `OperatorConsole::new(pools, secret).read_only().router()`; `router_with_pools(registry, pools, secret)` → `OperatorConsole::new(pools, secret).router()`; add `.provisioner(p)`, `.impersonation(tenant_secret, handoff_url)` and `.brand_storage(s)` for `router_with_provisioning` / `_impersonation` / `_brand_storage` / `router_full`. The registry is taken from `pools`; `Arc<TenantPools<_>>` passes as is.
- **`DatabasePools` and its stack are removed.** Use `TenantPools::<DB>::new(registry).url_template("sqlite://data/{slug}.db")` and `TenantContext` / `Tenant<DB>` in place of `DatabasePools`, `DatabaseTenantContext` and `DatabaseTenant`. For a registry on another backend than the tenants, build `TenantPools::<Sqlite>::with_registry(registry_pool)`. A `&mut TenantConn` (from `pools.acquire(&org)` or `Tenant::into_conn()`) runs the ORM's `_on` calls, as `&mut DatabaseConn` did.
- **`TenantPools` accessors, one per need, all refusing a tenant in maintenance:** `registry()` returns `&sql::Pool` (was `registry_inner()`, and on PG the `PgPool` one: call `.as_postgres()`), `scoped_pool(org)` returns `sql::Pool` (was `scoped_pool_dyn`; the PG `scoped_pool` returned `PgPool`: call `.as_postgres()`), `acquire(org)` on every backend (was `database_acquire` off PG), `ddl_pool(org)`. `pool_for_org`, `database_pool_for_org`, `TenantPool`, `NoSchemaPool` and `TenantDb::SchemaPool` are gone.
- **`tenancy::migrate_tenants(&pools, dir, MigrateOptions::new())` is the one fleet entry**: it migrates the registry and every tenant with the project's engine (v1 or v2). Add `.registry_url(url)` for schema tenants and `.observer(&o)` for progress. The old Postgres `migrate_tenants(pools, dir, url)` is now `migrate_tenants_pg`; it, `migrate_tenants_with_progress`, `migrate_tenants_db*`, `migrate_tenants_dyn*` and `migrate_registry*` are engine v1 only and hidden from the docs.
- A database-mode org whose `backend_kind` is not the pools' backend is refused with `TenancyError::BackendMismatch`. Fix the row with `manage repair-tenant --backend`.
- `M2MManager` and `GenericM2MManager` fields are private: read them through the methods of the same name (`through()`, `src_col()`, ...) and get a manager from the derived `<name>_m2m()`.
- `PageInfo::new(current_page, total_pages)` builds the `PageInfo` that `LinkHeaderBuilder::with_page_info` takes.
- `core::tenant::{OrgGeneration, org_generation}` are crate-private.
- **Identity types.** `tenancy::auth_backends::AuthUser` is removed: an `AuthBackend` returns `Option<AuthenticatedUser>`, built with `AuthenticatedUser::new(user_id, username).superuser(flag)` or `AuthenticatedUser::of(&user)?`. Read it with `id()`, `username()`, `is_superuser()`.
- `Principal`'s fields are private. `Principal::user(id, su, tenant)` → `Principal::user(id).superuser(su).tenant(slug)` (a `TenantSlug`, not a `String`); `Principal::admin(id)` takes a `UserId`; read `user_id()`, `is_superuser()`, `tenant_slug()`, `kind()`, `agent_id()`. `PrincipalKind::Agent` is `Agent(AgentId)`. `may_access(owner, ..)` takes a `UserId`.
- `UserId` moved to `rustango::core` (`auth::UserId` and `auth::permissions::UserId` still resolve). `JwtLifecycle::{issue_pair, issue_pair_with, issue_pair_for_tenant, issue_access_with, issue_access_for_tenant}` and `JwtBackend::{issue, issue_for_tenant}` take a `UserId`: pass `user.user_id()?` or `UserId::new(id)`. `JwtClaims::user_id_in` returns `Result<UserId, ClaimsError>` (it was a `&'static str` error); `JwtClaims.typ` is `TokenType::Access` / `Refresh` (compare with those, not strings).
- `McpAgent.agent_id` is an `AgentId` and `McpAgent.user_id` an `Option<UserId>`; `mcp::auth::issue_agent_token` takes the same types. `.get()` gives the raw `i64`.
- `SessionStore::login(&id.to_string(), ..)` → `login(user.user_id()?, ..)`; `sessions_of`, `revoke`, `revoke_all` and `CurrentSession::login` take a `UserId` or a `&str` key the same way. `Session::user()` / `CurrentSession::user()` return `Option<SessionOwner>`: `.user_id()` for a user, `.as_str()` for the key. Stored sessions keep working.
- `AdminSession.user_id` is `Option<i64>`, `None` while an operator impersonates (it was `0`). `TenantSessionPayload::new` takes a `UserId`; its `uid` and `imp` fields are private: read `user_id()` (`None` for an impersonation) and `impersonated_by()`. Cookies keep their format.
- `login_required`, `user_passes_test`, `permission_required` and the other `auth::decorators` gates now admit a user `require_auth` proved (Basic, Bearer, your backend), not only a session cookie. A route that relied on a Bearer client being refused there needs its own check. A session user behind a gate is now an `AuthenticatedUser` too, so `CurrentUser`, `require_perm` and the ViewSet superuser checks see it. A credential bound to another tenant, a credential with no tenant, and an agent token get 403 instead of being ignored; a session cookie beside an agent token no longer passes.
- `ModelSchemaParts` gains `table_schema`: add `table_schema: None` to its literals. `ModelSchema` (`table_schema`) and `TableSnapshot` (`schema`) are `#[non_exhaustive]` and have no literals to change.
- Tenancy registries get the table `rustango_tenant_siblings` (system app `rustango_tenancy_siblings_registry`) on their next registry migration. Sibling names must be lowercase `[a-z][a-z0-9_]*`. Changing `[tenancy.schema_aliases]` for existing tenants is not supported: the claims check refuses a run whose names differ (`RuleChanged`).
- Engine v1 files may now carry `schema` on a table (additive; only models with `schema = "…"` write it). `makemigrations` refuses a changed `schema` with `MigrateError::MovedTable`; move the project to engine v2 (`manage dbmigrate adopt`) for that.
- Engine v2 files that place a table (`schema` on a table, `move_table`) are op `v` 2, and file `format` 2 for a move or a placed squash; older releases refuse them with "upgrade rustango". Every other file stays format 1 / v 1.
- Engine v2 no longer refuses a project with a managed `schema = "…"` model: it places the table as the rule says; under tenancy with no rule `make` and tenant runs refuse it, as engine v1 does. The ledger's `engine_version` now names the release that wrote a row's plan, not the last one to touch it.
- New variants `TenancyError::SiblingRights`, `rights::RequiredRights::Siblings` and `AdminRight::Sibling` (all `#[non_exhaustive]` enums). `create-tenant --database-url` on MySQL now asks for every migrate right on each sibling (SELECT through REFERENCES), not only `CREATE`; grant the exact sibling name, and the tenant login's `user@'%'` account only.
- Under `[tenancy.schema_aliases]`, `purge-tenant` drops the siblings in `rustango_tenant_siblings`; a name another tenant claimed, or a shared one, refuses the purge. A MySQL server create refuses a sibling database that exists already: drop or rename it first.
- `[tenancy.schema_aliases]` refuses at boot a shared name (no capture) that is not lowercase `[a-z][a-z0-9_]*` or is reserved (`public`, `sys`, `information_schema`, `pg_*`, the engine's schemas). Rename the shared database or schema. `TenantMigrationOutcome::databases` no longer lists shared names.
- Manage verbs, `migrate_tenants` and `Builder::migrate` / `seed_with` now refuse a registry whose name the alias pattern matches, as the server did. Narrow the pattern.
- The ORM's `_on` calls on Postgres take `&PgPool`, `&mut PgConnection`, `&mut PgListener` (the executors sqlx 0.9 has) or a `&mut TenantConn`; a custom sqlx executor type no longer does. On a held tenant connection write `fetch_on(&mut conn)` rather than `&mut **conn`, which names no tenant.
- `TenantPoolInvalidator` and `TenantProvisioner` are sealed: only `TenantPools` and `Provisioner` implement them, so they can gain methods in a minor release.
- Hidden from the docs and not covered by semver (still callable): the engine v1 internals `migrate::{ddl, diff, invert, make, scaffold, snapshot}` (their root re-exports `make_migrations*`, `detect_changes`, `SchemaChange` and the snapshot types stay), `render_changes*`, `RenderedBatch`, `invert`, `sqlmigrate_one`, `render_changes_between`, `registered_models`; every `*_pool_with_ledger*` function and `migrate_pool_with_progress`, which `Builder` covers (`Builder::new().ledger(..).fake_initial(true).migrate_with_progress(&pool, dir, &observer)`); `migrate::v2::{DataStep, leaked_bytes}`; `auth::passkey::verify` (`Es256Key` stays at `auth::passkey::Es256Key`); the `Dialect` methods other than `kind`, `name`, `quote_ident`, `push_quoted_ident`, `quote_literal`, `placeholder`, `push_placeholder`, `max_bind_params`, `supports_returning` and `compile_*`; and the derive plumbing in `rustango::sql` (`try_get_returning*`, `returning_has_*`, `apply_auto_pk`, `*ReturningRow`, `select_rows_*_with_related`, `fetch_with_prefetch_related*`, `insert_returning_pool` / `_tx`, `InsertReturningPool`).

- **Model shortcuts are on prelude traits: add `use rustango::prelude::*;`** where you call them. Without it a call fails with E0599 "items from traits can only be used if the trait is in scope". `#[derive(Model)]` keeps only the write core inherent: `objects`, `insert` / `insert_on` / `insert_tx`, `save` / `save_on` / `save_tx`, `save_if` / `save_if_on`, `delete` / `delete_on` / `delete_tx`. The rest moved to `ModelShortcuts` (every model: `all`, `count`, `exists`, `first`, `paginate`, `bulk_insert`, `bulk_upsert` …), `PkShortcuts` (models with a primary key: `find`, `find_or_fail`, `find_many`, `refresh_from_db`, `save_partial`, `upsert`, `destroy` …) and `SoftDeleteShortcuts` (`soft_delete`, `restore` …).
  - A field or your own inherent method named like a shortcut now compiles and wins; call the shortcut as `<Post as ModelShortcuts>::count(&pool)`. A field named like a write-core method, or starting with `__rustango_`, is a compile error: rename it and keep the column with `#[rustango(column = "…")]`.
  - Removed, use the `QuerySet`: `Post::query()` → `Post::objects()`. `Post::sum` / `avg` / `min` / `max(col, &pool)` → `Post::objects().sum(col, &pool)` (and the others).
  - Removed, every model-level `where_*`: `Post::where_(col, v, &pool)` → `Post::objects().where_(Post::col.eq(v)).fetch(&pool)`; `where_ne` / `where_gt` / `where_gte` / `where_lt` / `where_lte` → `.ne` / `.gt` / `.gte` / `.lt` / `.lte`; `where_in` / `where_not_in` → `.is_in` / `.not_in` (or `find_many` for keys); `where_null` / `where_not_null` → `.is_null()` / `.is_not_null()`; `where_between` → `.between(lo, hi)`; `where_not_between` → `.filter("col__not_between", SqlValue::List(vec![lo, hi]))`; `where_like` / `where_ilike` / `where_not_like` / `where_not_ilike` → `.like` / `.ilike` / `.not_like` / `.not_ilike`; `where_starts_with` / `where_ends_with` / `where_contains` → `.filter("col__startswith", v)` / `__endswith` / `__contains`; `where_year` / `where_month` / `where_day` / `where_hour` / `where_minute` → `.filter("col__year", n)` …; `where_any` / `where_all` → a `Q` with `|` / `&`.
  - Renamed: the generic FK accessor `{name}_pool(&pool)` → `{name}(&pool)`, e.g. `target_pool` → `target`.
  - `bulk_insert` / `bulk_insert_on` take `&mut [Self]` and `insert_or_ignore` takes `&mut self` on every model; models without an `Auto` field took `&[Self]` / `&self`.
  - The futures of shortcuts taking a closure (`chunk`, `chunk_by_id`, `each`, `first_or`, `find_or`, `find_or_new`, `find_or_insert`) are `Send` when the closure is; generic code over `M: PkShortcuts` that spawns them must say so. `contains_pk` no longer needs a `Send` key.
  - `upsert` still needs an `Auto` primary key and `insert_or_ignore` a model without `audit`; elsewhere the call fails on a `__Upsert` / `__InsertOrIgnore` bound. The reads (`all`, `count`, `first`, `paginate` …) are on models without a primary key too.
- **An over-cap `IN` / `NOT IN` list is a typed error.** A `QuerySet` list bound one key per bind (dates, decimals, mixed types) drops exact duplicates; one that still passes the bind cap fails with `ExecError::InListUnsplittable` (`SqlError::InListUnsplittable` from `compile`), where the driver failed before.

## 0.90.0

- **Config structs are `#[non_exhaustive]`**: struct literals for them no longer compile. Use `Foo::default()` (or `Foo::new(..)`) plus the `with_*` setters, or assign public fields (`let mut c = Foo::default(); c.x = 1;`). Types: every `*Settings` section and `Settings`, `LoginRequiredConfig`, `LoginLimits`, `CsrfConfig`, `RetryPolicy`, `WsConfig`, `EmailJobConfig`, `StartAppOptions`, `PruneOptions`, `ExplainOptions`, `SaveOpts` (`SaveOpts::new(disk, bytes, mime, filename)`), `UploadIntent`, `CreateTenantOpts`, `MemberAuthConfig`, `TenantPoolsConfig`, `DbServerSpec`, `ProvisionRequest`, `WebhookConfig`, `ServerConfig`, `RouteConfig`, `tenancy::auth_routes::Config`, `ViewSetPerms`, `ViewSetThrottle`, `OrgPatch`, `AuditFilter`, `SecurityHeadersLayer`, `CompressionLayer`, `TrailingSlashLayer`, `CspNonceLayer`, `EtagLayer`, `RequestIdLayer`, and the persisted payloads `SessionPayload`, `MemberSessionPayload`, `TenantSessionPayload`, `HandoffPayload`, `AdminSession`, `OAuth2Flow` (`::new(state, verifier, created_at)`), `WebhookEvent` (`::new(id, event, url, body, signature)`), `email::Email` (`Email::default().with_to(..)`), `email::Attachment` (`::new(name, bytes)`), flash `Message` (`::new(level, body)`). Patterns on them need `..`.
- **Templates run on Tera 2.4** (was 1.20). Most templates keep working; run `manage check --templates` (no database) to load yours and list every syntax error and unknown name with its file and line. Then check these:
  - Template macros are gone: `{% macro %}` / `{% import %}` become Tera components, defined as `{% component card(title) %}…{% endcomponent card %}` and called as `{{<card title={post.title}/>}}`.
  - Removed built-ins: filters `date`, `slice`, `concat`, `map`, `filter`, `urlencode`, `urlencode_strict`, `slugify`, `filesizeformat`, `striptags`, `addslashes`, `spaceless`, `trim_start_matches`, `trim_end_matches`, `json_encode`; renamed `linebreaksbr` → `newlines_to_br`, `as_str` → `str`; functions `now`, `get_random`, `get_env`; tests `matching`, `divisibleby` → `divisible_by`, `object` → `map`. `html_tera()` still has rustango's `json_encode` and, with `template_views`, `filesizeformat`, `striptags`, `addslashes`, `slugify_unicode`, `iriencode`, `dateformat` / `timeformat` and the rest of its filters.
  - `default` takes `value=` and `truncate` takes `length=`; tuple items are `k[0]`, not `k.0`.
  - Undefined values: `{{ missing.x | default(value="") }}` is an error when `missing` itself is undefined; test with `{% if missing is defined %}`. Tera's own `safe` renders an undefined value as empty (rustango's filters still refuse it).
  - A struct in the context loops in field order (was alphabetical).
  - `/` is no longer escaped as `&#x2F;`, and `'` escapes as `&#39;` (was `&#x27;`).
- Tera checks filter and function names when templates load: register your own (`i18n::tera_tags::register`, `AssetManifest::register_tera`, `tera.register_filter`) on `html_tera()` **before** `load_glob(&mut tera, "templates/**/*")`. `html_tera()` / `html_tera_from_glob()` already hold every rustango filter, function and `register_template_filter!` extension. `EmailRenderer::configure` can no longer add a filter that loaded templates use: build the Tera and call `EmailRenderer::from_tera`.
- Filters you register with `register_template_filter!` keep their signature; change `tera::Result` to `rustango::templates::extensions::Result`. Code calling Tera directly uses Tera 2's API (`Context::from_serialize`, `Kwargs`); name it as `rustango::templates::tera` or depend on `tera = "2.4"`.
- `default` shrank to `postgres`, `manage`, `admin`, `config`, `serializer`, `runserver`, `template_views` and `email` (275 crates, was 329). Left out: `http-client`, `oauth2`, `storage`/`storage-s3`/`storage-azure`, `websocket`, `sse`, `jobs`, `webhook-delivery`, `media`, `uploads`, `compression`, `openapi`, `notifications`, `scheduler`, `secrets`, `totp`, `jwt`, `hmac-auth`, `api_keys`, `sessions`, `casts`, `csp-nonce`, `auth_flows`, `signed_url`, `webhook`. Add `features = ["batteries"]` to get the old set; `cargo rustango new` projects already name it.
- Rust 1.94 or newer is required (was 1.88). Update with `rustup update`.
- rustango is on sqlx 0.9.1. Move your own `sqlx` dependency to 0.9, or drop it and use `rustango::sql::sqlx`: only one `libsqlite3-sys` can link (`links = "sqlite3"`), so a crate on sqlx 0.8 does not resolve beside rustango.
- Raw sqlx on SQL text built at run time needs `sqlx::AssertSqlSafe(...)` (literals do not): `sqlx::query(sqlx::AssertSqlSafe(format!(...)))`. Tests can call `rustango::testkit::sql::query(...)` instead. Keep values in binds.
- MySQL logins using `caching_sha2_password` need TLS (the default `ssl-mode=PREFERRED`, or `REQUIRED`): with `ssl-mode=DISABLED` a login the server has not cached is refused. So a MySQL 8 database server saved with TLS `disable` can no longer provision tenants (each new login is uncached): set it to `prefer` or `require`.
- A schema-mode tenant whose stored schema name holds a tab or line break no longer gets a scoped pool: rename the schema.
- `rustango-orm-macros` is removed and all its versions are yanked on crates.io: drop the dependency and write `use rustango::{Form, Model};` (same macros).
- `Cli::api` handlers no longer get `Extension<sqlx::PgPool>` (deprecated in 0.80.0); a handler still asking for it fails with a 500. Extract `Extension<rustango::sql::Pool>` and call `pool.as_postgres()` for the sqlx pool.
- The `ensure_table*` helpers, `orm::audit::{list, count, facet_counts, emit_one, emit_many, fetch_for_entity_pool, cleanup_*}`, `PgJobQueue::reclaim_stuck_jobs*`, `run_ddl_idempotent`, `user_roles_qs_pool` and `PoolTx::commit` / `rollback` return `ExecError` (was `sqlx::Error`). `?` into `ExecError` keeps working; a match on the driver error becomes `ExecError::Driver(e)`. Prefer `e.is_not_found()` over matching `Driver(RowNotFound)` and `e.db_code()` over reading the driver's code.

- reqwest is 0.13, and rustango builds its clients on rustls with ring and the webpki roots. A client you build yourself (`reqwest::Client::new()` or `builder()`) panics unless a rustls crypto provider is installed: start from `rustango::http::reqwest::client_builder()` or install ring first. Roots you add with `tls_certs_merge` join the pinned ones.
- `HttpClient::from_reqwest`, `S3Storage::with_http`, `AzureBlobStorage::with_http` and `OAuth2Provider::with_client_config` are now trait methods: `use rustango::http::reqwest::{FromReqwest, WithHttp, WithClientConfig};`. That module is exempt from semver; `oauth2::ClientConfig` is a deprecated alias of `http::reqwest::ClientConfig`.
- `From<reqwest::Error>` for `OAuthError` and `HttpError`, and `From<reqwest::Response>` for `ByteStream`, are gone. `Egress::public()` and `public_or_allowed()` return `Result<_, TargetError>` (match arms on `TargetError` need `_` for the new `Client` variant), and `CheckedTarget::url()` returns `&str`.
- Enable `query` or `form` on your own reqwest dependency if you call `.query()` or `.form()`: reqwest 0.13 made them opt-in.
- `email::Email` deserializes with any field left out (each takes its default), so JSON without `cc`, `bcc` or `headers` no longer fails to parse.
- Generic tenancy code takes `DB: rustango::tenancy::TenantDb` (sealed; Postgres, MySQL, SQLite) where it took `DB: sqlx::Database` plus `rustango::sql::Pool: From<sqlx::Pool<DB>>`. `TenantPools`, `TenantPool`, `Tenant`, `DatabasePools`, `DatabaseTenant` and `server::Builder` require it. Use `DB::into_pool(p)` where you wrote `Pool::from(p)` in such code.

  ```rust
  // before
  async fn f<DB: sqlx::Database>(pools: &TenantPools<DB>) where Pool: From<sqlx::Pool<DB>> {}
  // after
  async fn f<DB: TenantDb>(pools: &TenantPools<DB>) {}
  ```
- `TenantPools::database_pool_for_org` returns `Arc<sqlx::Pool<DB>>` (was `TenantPool<DB>`): drop the `TenantPool::Database { pool }` match. `TenantPool::Schema`'s `registry` is `DB::SchemaPool` (`RegistryPool` on Postgres, the empty `NoSchemaPool` on MySQL and SQLite), and the variant exists without the `postgres` feature.
- `jobs::Job`, `jobs::JobQueue` and `oauth2::ProviderLoader` are native async traits: drop `#[async_trait]` from your impls (it no longer compiles) and keep the `async fn`s. Drop the `async-trait` dependency if nothing else uses it. `Cache`, `Storage`, `Mailer`, `AuthBackend`, `OrgResolver`, `MediaAuthorizer`, `Secrets`, `SecretsResolver` and `S3CredentialProvider` still take `#[async_trait]`.

  ```rust
  // before
  #[async_trait::async_trait]
  impl Job for SendReceipt {
      const NAME: &'static str = "send_receipt";
      async fn run(&self) -> Result<(), JobError> { Ok(()) }
  }
  // after
  impl Job for SendReceipt {
      const NAME: &'static str = "send_receipt";
      async fn run(&self) -> Result<(), JobError> { Ok(()) }
  }
  ```

---

## 0.80.0

- `PrivilegeReport::backend` is a `DialectKind` (was `&'static str`), `RequiredRights::rights` takes one, and `RightsReport::backend()` returns one: compare with `DialectKind::Mysql` etc., or call `.name()` for the old text. `DbServer::backend` is a `BackendKind` (was `String`) and `DbServer::backend_kind()` is gone: use the field. The `backend` column is unchanged, so no migration.
- `Cli::api()` handlers in single-database serving extract `Extension<rustango::sql::Pool>` on every backend. On Postgres `Extension<sqlx::PgPool>` still works but is deprecated and goes in 0.90.0: change the extractor; `Pool::as_postgres()` returns the sqlx pool. Under `Cli::tenancy` neither is injected: use the `Tenant` extractor for the tenant's pool.
- `TenantPool::Schema { schema, registry }`: `registry` is now an opaque `RegistryPool`, not a `PgPool`. Match with `Schema { schema, .. }`; for the pool use `TenantPools::acquire` or `scoped_pool`. `TenantPool::pool()` is deprecated, as it returns the registry pool for a schema tenant: use `TenantPools::acquire`, or `TenantPool::database()` for a database-mode tenant.
- ViewSet JSON writes and `ModelFormFor::from_json` refuse a non-string value on a string field, a number on a bool or binary field, and an array or object outside JSON, array, range, hstore, vector and geometry fields (a ViewSet 400, a `from_json` field error). Send such values as JSON strings.
- Engine v1 on MySQL (any retype or resize) and Postgres (a retype to a type that no longer compares) drops the FKs on and to the column, composite ones and ones no model declares included, and adds them back at the end as they were. One that cannot follow the new type, such as a column of a table no model owns, fails the migration: Postgres rolls back; MySQL logs the statements that restore the rest. Retype such a column in the same migration (`RunSQL`).
- `transaction_pool` and `write_transaction` inside an `atomic` block on the same pool now return `ExecError::InAtomic`. Use a nested `atomic` to join the block, or `own_transaction` for work that must commit on its own.
- `ForeignKey::get` on a model that several FKs target through different `on` columns matches the column the key's type fits, and returns `ExecError::AmbiguousForeignKeyTarget` when it fits several (it used the PK). Load such rows with a query on the `on` column. `ExecError` has a new variant.
- JWT revocations now go to `DbJtiStore` (table `rustango_used_jti`, created by `migrate-registry`) on the registry of the request's tenant context, for `auth_routes::JwtAuth`, `JwtLifecycle` and the MCP routers. A `JwtLifecycle` used outside those routers refuses every token until you call `.with_jti_store(...)`: `Arc::new(DbJtiStore::new(registry))`, or `Arc::new(InMemoryJtiStore::new())` for one process.
- `JwtBackend` now checks revocations by default (the same registry `DbJtiStore`) and its tokens carry a `jti`, so a logout ends them. Outside a `require_auth` tenant request it refuses tokens with a `jti` until you call `.with_jti_store(...)` with the store your `JwtLifecycle` uses.
- `JtiBlacklist::shared()` is gone: build `JtiBlacklist::with_store(Arc::new(DbJtiStore::new(registry)))`.

- The permission functions (`has_perm_pool`, `assign_role_pool`, `grant_role_perm_pool`, `set_user_perm_pool`, the `_for_model` and `_tx` forms, …) take `UserId` / `RoleId` instead of `i64`, and the role creators return `RoleId`. There is no `From<i64>`: wrap a raw id with `UserId::new` / `RoleId::new`, or take it from the row with `user.user_id()?` / `role.role_id()?`; `.get()` reads the raw value.

  ```rust
  // before
  assign_role_pool(user.id.require()?, role_id, &pool).await?;
  has_perm_pool(session_uid, "post.change", &pool).await?;
  // after
  let role_id: RoleId = create_role_pool("editor", "", &pool).await?;
  assign_role_pool(user.user_id()?, role_id, &pool).await?;
  has_perm_pool(UserId::new(session_uid), "post.change", &pool).await?;
  ```

- The doc-hidden `rustango::__uuid`, `__tracing`, `__chrono`, `__serde`, `__serde_json`, `__rust_decimal`, `__axum` and `__private_runtime` are gone; derives reach the crate through `rustango::__rt` (also hidden, not public API). Code that named them depends on the crate directly instead.

- `rustango::sql::LoadRelatedMy`, `LoadRelatedSqlite` and `MysqlAutoIdSet` are no longer public; derives still implement them. `DecodeModel`, `LoadRelated`, `FkPkAccess`, `HasPkValue`, `AssignAutoPkPool` and the `Maybe*` markers are hidden from the docs and may change: in generic code bound on `QuerySet<T>: FetcherPool<T>` (or the other extension traits) instead.

- Every public enum is now `#[non_exhaustive]`, as are output-only structs (reports, outcomes, events, observer contexts such as `PruneReport`, `TenantMigrationReport`, `PostSaveContext`, `ConnectDiagnosis`, `JobDeadLetter`). The ones left closed are the value wrappers `Auto` and `ForeignKey`, and enums fixed by a spec (`SameSite`, `ChangeFreq`, `Weight`, `ParameterIn`, `NullsOrder`, `CursorDirection`). Add a `_ =>` arm to a `match` on one of the enums (`Pool`, `DialectKind`, `TenantPool`, `Operation`, `MigrationEvent`, and the rest), and write `..` in a pattern that destructures one of the structs. You can no longer build these structs with a literal outside the crate.

Removed (each was `#[deprecated]`):

- Derived `<child>_set_pool`, `save_pool`, `delete_pool`, `insert_pool`: drop the `_pool` suffix (`save`, `delete`, `insert`, `<child>_set`).
- `audit::emit_one_pool` / `emit_many_pool`: use `audit::emit_one` / `emit_many`.
- `ViewSet::router_pool`: use `ViewSet::router`.
- `MediaManager::new_pool`: use `MediaManager::new`. `pool_dyn`: use `pool()`. `list_collections`: use `list_collections_paged`.
- `AccessLogLayer::trust_proxy_headers`: use `use_real_ip`.
- `session::load_session_secret_for_tier`: use `try_load_session_secret_for_tier` and report the error.
- `tenancy::member_auth::find_or_provision_member` and `MemberSignIn`: call `sso::policy::admit` with `ResolvedProvider::effective_policy()` and `TenantAccounts(pool)`.
- `tenancy::authenticate_user` (PostgreSQL connection): use `authenticate_user_pool`.
- `admin::session::is_superuser`: use `auth::object_permissions::is_superuser`. `admin::AdminQuerySetHook`: use `auth::object_permissions::QuerySetScope`. `admin::AdminObjectPermission`: use `auth::object_permissions::ObjectPermission`.
- `admin::totp_store::confirmed_secret`: use `confirmed_secret_checked`.
- `tenancy::provision_store::append_event` / `finish_run`: use `append_event_text` / `finish_run_text`.

- `rustango::manage` now exists without the `manage` feature; it then holds only `manage::migrate`, the migration CLI. `Cli` and the commands still need `manage`.

### Module moves in 0.80.0

Root modules moved into groups. The old paths worked as hidden aliases until 0.95.0, which removed them; write the new ones. This table maps each old path to its new one. Tracing targets keep their old names (`rustango::cors`, `rustango::access_log`, ...).

| old path | new path |
|---|---|
| `rustango::test_client` | `rustango::testkit::client` |
| `rustango::test_server` | `rustango::testkit::server` |
| `rustango::test_assertions` | `rustango::testkit::assertions` |
| `rustango::test_filter` | `rustango::testkit::filter` |
| `rustango::test_data` | `rustango::testkit::data` |
| `rustango::test_factory` | `rustango::testkit::factory` |
| `rustango::test_settings` | `rustango::testkit::settings` |
| `rustango::test_db` | `rustango::testkit::db` |
| `rustango::numberformat` | `rustango::text::numberformat` |
| `rustango::timesince` | `rustango::text::timesince` |
| `rustango::dateformat` | `rustango::text::dateformat` |
| `rustango::dateparse` | `rustango::text::dateparse` |
| `rustango::dates` | `rustango::text::dates` |
| `rustango::http_date` | `rustango::text::http_date` |
| `rustango::base36` | `rustango::text::base36` |
| `rustango::base62` | `rustango::text::base62` |
| `rustango::lorem` | `rustango::text::lorem` |
| `rustango::csv` | `rustango::text::csv` |
| `rustango::signing` | `rustango::crypto::signing` |
| `rustango::signed_url` | `rustango::crypto::signed_url` |
| `rustango::secrets` | `rustango::crypto::secrets` |
| `rustango::sealed` | `rustango::crypto::sealed` |
| `rustango::random` | `rustango::crypto::random` |
| `rustango::cors` | `rustango::middleware::cors` |
| `rustango::rate_limit` | `rustango::middleware::rate_limit` |
| `rustango::rate_limit_cache` | `rustango::middleware::rate_limit_cache` |
| `rustango::request_id` | `rustango::middleware::request_id` |
| `rustango::ip_filter` | `rustango::middleware::ip_filter` |
| `rustango::host_validation` | `rustango::middleware::host_validation` |
| `rustango::ssl_redirect` | `rustango::middleware::ssl_redirect` |
| `rustango::body_limit` | `rustango::middleware::body_limit` |
| `rustango::request_timeout` | `rustango::middleware::request_timeout` |
| `rustango::atomic_request` | `rustango::middleware::atomic_request` |
| `rustango::real_ip` | `rustango::middleware::real_ip` |
| `rustango::idempotency` | `rustango::middleware::idempotency` |
| `rustango::maintenance` | `rustango::middleware::maintenance` |
| `rustango::trailing_slash` | `rustango::middleware::trailing_slash` |
| `rustango::method_override` | `rustango::middleware::method_override` |
| `rustango::security_headers` | `rustango::middleware::security_headers` |
| `rustango::csp_nonce` | `rustango::middleware::csp_nonce` |
| `rustango::compression` | `rustango::middleware::compression` |
| `rustango::etag` | `rustango::middleware::etag` |
| `rustango::access_log` | `rustango::middleware::access_log` |
| `rustango::tenant_log` | `rustango::middleware::tenant_log` |
| `rustango::tracing_layer` | `rustango::middleware::tracing_layer` |
| `rustango::server_timing` | `rustango::middleware::server_timing` |
| `rustango::debug_panel` | `rustango::middleware::debug_panel` |
| `rustango::livereload` | `rustango::middleware::livereload` |
| `rustango::errors` | `rustango::http::error_pages` |
| `rustango::api_errors` | `rustango::http::api_errors` |
| `rustango::problem_details` | `rustango::http::problem_details` |
| `rustango::content_negotiation` | `rustango::http::content_negotiation` |
| `rustango::cookies` | `rustango::http::cookies` |
| `rustango::http_methods` | `rustango::http::methods` |
| `rustango::http_query` | `rustango::http::query_string` |
| `rustango::params` | `rustango::http::params` |
| `rustango::shortcuts` | `rustango::http::shortcuts` |
| `rustango::redirects` | `rustango::http::redirects` |
| `rustango::urls` | `rustango::http::urls` |
| `rustango::url_codec` | `rustango::http::url_codec` |
| `rustango::csv_response` | `rustango::http::csv_response` |
| `rustango::messages` | `rustango::http::messages` |
| `rustango::sse` | `rustango::http::sse` |
| `rustango::ws` | `rustango::http::ws` |
| `rustango::webhook` | `rustango::http::webhook` |
| `rustango::http_client` | `rustango::http::http_client` |
| `rustango::outbound` | `rustango::http::outbound` |
| `rustango::static_files` | `rustango::http::static_files` |
| `rustango::health` | `rustango::http::health` |
| `rustango::template_views` | `rustango::templates::views` |
| `rustango::template_debug` | `rustango::templates::debug` |
| `rustango::template_context_processors` | `rustango::templates::context_processors` |
| `rustango::template_extensions` | `rustango::templates::extensions` |
| `rustango::default_filters` | `rustango::templates::default_filters` |
| `rustango::humanize` | `rustango::templates::humanize` |
| `rustango::sitemaps` | `rustango::templates::sitemaps` |
| `rustango::syndication` | `rustango::templates::syndication` |
| `rustango::flatpages` | `rustango::templates::flatpages` |
| `rustango::serializer` | `rustango::api::serializer` |
| `rustango::openapi` | `rustango::api::openapi` |
| `rustango::jsonapi` | `rustango::api::jsonapi` |
| `rustango::api_version` | `rustango::api::api_version` |
| `rustango::pagination` | `rustango::api::pagination` |
| `rustango::viewset` | `rustango::api::viewset` |
| `rustango::audit` | `rustango::orm::audit` |
| `rustango::contenttypes` | `rustango::orm::contenttypes` |
| `rustango::soft_delete` | `rustango::orm::soft_delete` |
| `rustango::composite_pk` | `rustango::orm::composite_pk` |
| `rustango::inheritance` | `rustango::orm::inheritance` |
| `rustango::manager` | `rustango::orm::manager` |
| `rustango::casts` | `rustango::orm::casts` |
| `rustango::prunable` | `rustango::orm::prunable` |
| `rustango::fixtures` | `rustango::orm::fixtures` |
| `rustango::databases` | `rustango::orm::databases` |
| `rustango::signals` | `rustango::orm::signals` |
| `rustango::access` | `rustango::auth::access` |
| `rustango::passwords` | `rustango::auth::passwords` |
| `rustango::password_hashers` | `rustango::auth::password_hashers` |
| `rustango::password_validators` | `rustango::auth::password_validators` |
| `rustango::jwt` | `rustango::auth::jwt` |
| `rustango::jti_store` | `rustango::auth::jti_store` |
| `rustango::totp` | `rustango::auth::totp` |
| `rustango::passkey` | `rustango::auth::passkey` |
| `rustango::hmac_auth` | `rustango::auth::hmac_auth` |
| `rustango::api_keys` | `rustango::auth::api_keys` |
| `rustango::bearer` | `rustango::auth::bearer` |
| `rustango::auth_decorators` | `rustango::auth::decorators` |
| `rustango::auth_flows` | `rustango::auth::flows` |
| `rustango::permissions` | `rustango::auth::permissions` |
| `rustango::object_permissions` | `rustango::auth::object_permissions` |
| `rustango::account_lockout` | `rustango::auth::account_lockout` |
| `rustango::login_field` | `rustango::auth::login_field` |
| `rustango::login_throttle` | `rustango::auth::login_throttle` |
| `rustango::oauth2` | `rustango::auth::oauth2` |
| `rustango::session` | `rustango::auth::signed_cookie` |
| `rustango::sessions` | `rustango::auth::session_store` |
| `rustango::sso` | `rustango::auth::sso` |
| `rustango::list_params` | `rustango::query::list_params` |
| `rustango::validators` | `rustango::core::validators` |
| `rustango::task_context` | `rustango::core::task_context` |
| `rustango::clock` | `rustango::core::clock` |
| `rustango::cache_fragment` | `rustango::cache::fragment` |
| `rustango::cache_page` | `rustango::cache::page` |
| `rustango::feature_flags` | `rustango::cache::feature_flags` |
| `rustango::distributed_lock` | `rustango::cache::distributed_lock` |
| `rustango::email_jobs` | `rustango::email::jobs` |
| `rustango::mailable` | `rustango::email::mailable` |
| `rustango::email_templates` | `rustango::email::templates` |
| `rustango::webhook_delivery` | `rustango::jobs::webhook_delivery` |
| `rustango::uploads` | `rustango::storage::uploads` |
| `rustango::shutdown` | `rustango::server::shutdown` |
| `rustango::welcome` | `rustango::server::welcome` |
| `rustango::extractors` | `rustango::tenancy::extractors` |
| `rustango::tenancy::{Org, OrgGeneration, StorageMode, BackendKind, org_generation}` | `rustango::core::tenant::…` |
| `rustango::tenancy::{TenantSlug, RequestTenant, TenantPathPrefix}` | `rustango::core::tenant::…` |
| `rustango::tenancy::request_tenant` | `rustango::core::tenant` |
| `rustango::tenancy::permissions` | `rustango::auth::permissions` |
| `rustango::tenancy::{has_perm_pool, create_role_pool, user_roles_pool, …, UserId, RoleId}` | `rustango::auth::permissions::…` |
| `rustango::tenancy::principal` | `rustango::auth::principal` |
| `rustango::tenancy::{User, Principal, OptionalPrincipal, PrincipalKind, AuthenticatedUser, CurrentUser}` | `rustango::auth::…` |
| `rustango::admin::object_permissions::{AdminWrite, AdminSuperuserFields}` | `rustango::auth::object_permissions::…` |
| `rustango::migrate::manage` | `rustango::manage::migrate` |

---

## 0.73.0

- `Op` has a new variant, `SameInstant` (`Op` is `#[non_exhaustive]`; add a wildcard arm to exhaustive matches).
- Engine v1 on MySQL writes one `MODIFY COLUMN` per altered field (two when NULLs are filled after a retype). `sqlmigrate` output for such migrations is shorter; the end schema is the same.
- `ModelSchema` has a new field, `temporary` (and `ModelSchemaParts` with it); `ExecError` a new variant, `TempTable`. `ModelSchema::new` sets `temporary: false`. A model whose table starts with `tmp_` must be `temporary`: rename such a table.
- MySQL and SQLite write an `IN` list of one bindable type as `IN (SELECT … FROM JSON_TABLE(?…))` / `IN (SELECT value FROM json_each(?))` with one bind. Code that matched the SQL text or counted binds sees the new form.
- Engine v1 on Postgres: a retype to a type that no longer compares with the old one (a string to an integer) drops the single-column FKs on and to the column, including ones no model declares, and adds them back at the end of the migration as they were (validated again). One that cannot follow the new type fails the migration, which rolls back.

---

## 0.72.0

- `save_partial` returns `RowNotFound` instead of `Ok(0)` when no row matches the PK (an `Unset` PK, or a deleted row). Callers that matched on `Ok(0)` must handle the error.
- `upsert` fills `auto_now_add` fields from the stored row. On MySQL a model with such columns pays one extra `SELECT` by PK per upsert.
- `compression`, `csp-nonce`, `hmac-auth`, `uploads` and `websocket` no longer enable `admin`. An app that used them without naming `admin` and relied on the admin modules must add `admin` itself.
- `auto_now`, `auto_now_add` and soft-delete stamps on `self` are cut to microseconds, as stored.
  Code that compared them to its own `Utc::now()` at nanosecond precision may see them a few hundred nanoseconds earlier.
- Error text: a wrapper whose cause is its `source()` no longer repeats it. `MigrateError::Io`/`Json`, `MediaError`, `SessionError::Cache`, `UploadError::Storage`, `BrandError::Storage`, `MailableError`, `LoadsError::Sign`, `AuthError::Database`/`Exec`, `TenancyError::Secrets`, `SecretsError::Backend` and `RustangoError::Other` now print the wrapped error alone (the old prefix is gone). Every `RustangoError` variant does the same: the `sql: ` / `io: ` style label is gone and `source()` returns the wrapped error's own cause, not the wrapped error. `ConfigError::Io`/`Parse` print the path and the location or I/O kind, `ExecError::AuditWrite` the table, and `ShortcutError::Database` prints `database error`; print the cause with anyhow's `{:#}` or by walking `source()`. Match the variant, not the text.
- A share lock with `nowait` or `skip_locked` now emits it; on MySQL it is spelled `/*!80000 FOR SHARE … */ /*M! LOCK IN SHARE MODE … */`. A query that relied on the flag being ignored now fails fast or skips locked rows.
- Form and path values with a NUL byte are refused with a 400 on more routes (operator console, admin login, MCP token, media tag paths).
- `OrgResolver` gains `resolve_shared_in`, with a default: custom resolvers need no change.
- `FieldSchema` has a new `decimal` field (`max_digits` / `decimal_places`). A migration with a sized decimal writes its type as `decimal(P,S)`, which older releases cannot read.
- `tenancy::SchemaName` is new. Tenant migrate (both engines) checks a schema-mode row's stored name before it creates the schema, so a row naming `public` or a `pg_*` schema is refused instead of migrated into it.
- MySQL: migrating through a pool whose URL names no database now fails before the lock with `the MySQL URL names no database`; it failed at the ledger before. The lock name is unchanged, so older builds and this one still exclude each other.
- Engine v1 refuses to create a `hash` index on MySQL, where InnoDB built a btree. Declare it `btree` to run on MySQL.
- Engine v1 on MySQL drops the index a composite FK's drop used to leave behind, unless another FK leads with its column.
- Engine v2 schema tenants: runtime pools leave `public` off the `search_path` once the tenant has its v2 ledger, as its migrations do. An extension still in `public` is no longer reached from those tenants; move it with `ALTER EXTENSION <name> SET SCHEMA extensions`. Engine v1 tenants are unchanged.
- `template_views::BulkActionHandler` has a new `Tx` variant: an exhaustive `match` on it needs an arm.
- `AdminError::CascadeForbidden` has a new `action` field (`"delete"` or `"change"`): add it to literals, or `..` to patterns.
- A hard delete that sets a child's FK to NULL or its default now needs `{child}.change` and passes the child's "change" hook. Grant `change` on such children to staff who delete the parent.
- An admin inline child delete now checks the grandchild rows it cascades into, as a direct delete does.
- `totp_store::redeem_code` returns `false` for an unconfirmed device; finish enrollment with `confirm_with_code`.

---

## 0.71.0

0.71.0 is a major release: migrations engine v2 plus about 190 fixes. Upgrade in two parts. First move to
0.71.0 on engine v1 and deploy. Then, if you want, switch to engine v2 in a second deploy. Engine v1 still
works in 0.71.0, so the second part can wait.

### Breaking changes

Each item says what to change. Grep your code for the API it names.

- **Engine v1 refuses engine v2 projects.** The v1 verbs (`migrate`, `makemigrations`, `downgrade`,
  `showmigrations`, `migrate-tenants`, `migrate-registry`, …) and the v1 runner APIs refuse a project with an
  engine v2 file (`MigrateError::EngineV2`, which names the `dbmigrate` verb to run), a folder with both
  kinds (`MixedEngine`), and an engine v2 file in `system/` (`SystemChainV2`). A v1 migrate on a database
  switched to engine v2 is refused with `SwitchedToV2`; `runserver` and `Builder::migrate` warn and serve.
  *Change:* nothing until you switch; after the switch use the verb map below.
- **`Settings` has a `migrate` field** (`[migrate]`, `MigrateSettings`, which is `#[non_exhaustive]`).
  *Change:* add `..Default::default()` to a `Settings { .. }` literal.
- **`CsrfConfig` has a public field `token_api_prefixes`.** `Cli::with_csrf*()` puts `/api/auth` there.
  *Change:* add `..Default::default()` to a `CsrfConfig { .. }` literal.
- **`WsHub::upgrade(ws, shutdown)` is now `upgrade(ws, shutdown, &headers)`.** It answers 403 to a handshake
  whose `Origin` is neither the request's host nor in `WsHub::trusted_origins([..])`, and open WebSockets
  count against `RUSTANGO_MAX_CONNECTIONS`. A hand-written `on_upgrade` has no check.
  *Change:* add an `axum::http::HeaderMap` extractor and pass it; list other origins with `trusted_origins`;
  raise `RUSTANGO_MAX_CONNECTIONS` if sockets fill it.
- **`tenancy::manage::write_help` and `migrate::manage::run_pool_free` take the migrations dir.** Help lists the
  verbs of that project's engine. *Change:* pass the dir.
- **Aggregate bounds.** `QuerySet::sum`/`avg`/`min`/`max` and `Model::sum`/`avg`/`min`/`max` take
  `Option<U>: FlatScalar` instead of the `(Option<U>,)` row bounds. *Change:* fix generic code that named the
  old bounds.
- **`CtFilter` and generic subqueries.** `CtFilter` drops `parent_table` and `ct_table_col` for `ct_app_col`,
  `ct_name_col`, `app_label` and `model_name`; `subquery::generic_has_exists` and `generic_has_aggregate` take
  the parent `&'static ModelSchema` instead of its table name. *Change:* build them the new way.
- **MySQL needs `LOCK TABLES` for engine v1 FK changes.** A v1 step that changes an FK's `ON DELETE` (the
  repair in step 3 below included) swaps the FK under `LOCK TABLES`. *Change:* grant the migrate user the
  `LOCK TABLES` privilege.
- **`ContentType` has a unique index on `(app_label, model_name)`.** On engine v1 the next `migrate` writes a
  system step that adds it (an index already there is kept). `ContentType::upsert` targets that pair, not
  the primary key. *Change:* commit and deploy the new file in `system/migrations/` (step 3).
- **`editable = false` is enforced everywhere.** It keeps a field out of ViewSet bodies, `ModelForm`s,
  template views and admin inlines, not only the admin change form. `ModelForm::validate` refuses a
  `.fields([...])` list naming such a field. *Change:* set those fields in code, not from the request.
- **Media keys are locked.** `Media.disk` and `Media.storage_key` are `editable = false`. `purge`, the orphan
  sweeps and tenant decommission delete only keys of the shape the manager makes (`[prefix/]<uuid>-<name>`)
  and keep rows with any other key. *Change:* delete such objects yourself if you need to.
- **Cascading deletes need delete rights on the children.** A hard delete whose `ON DELETE CASCADE` reaches
  child rows is refused (403 naming the child table) unless the user may delete those rows too:
  `{child}.delete` in an admin with per-user perms, or on a ViewSet or template view gated by codenames; each
  child row must pass the child's scopes and "view" and "delete" hooks. *Change:* grant those codenames;
  deleting a user with roles or API keys needs `rustango_user_roles.delete` / `rustango_api_keys.delete` for
  a non-superuser.
- **Template views follow the admin's field rules.** `CreateView` and `UpdateView` leave out
  `register_admin_superuser_fields!` fields for anyone but a superuser, and read a field with
  `#[rustango(column = ...)]` by its field name only (a POST key naming the column is ignored). A `ListView`
  custom action is refused (403) when a selected row fails the "change" hook or a hook named after the action.
  *Change:* post field names; check your action hooks.
- **Sealed fields are sealed on every write.** The admin, `ModelForm`, `ModelFormFor` and `collect_values` seal
  a `Cast<EncryptedString>` field as an ORM save does. *Change:* re-enter any value an admin stored in plain
  text before; it fails to read now. `FormError::Seal` and `AdminError::CascadeForbidden` are new variants.
- **Audit rows mask secrets.** Every audit row stores `[set]` or `[changed]` for a secret column
  (`FieldSchema::is_credential`, sealed casts included). *Change:* code that reads old values from `changes`
  gets the marker.
- **`permissions::has_all_perms_pool` with an empty list returns `false`.** It returned `true` for any user.
  *Change:* pass at least one codename, or skip the check.
- **`forms::csrf::verify_form_token` refuses a POST without an `Origin` header.** It cannot see the request
  scheme. *Change:* send `Origin`, or use the CSRF layer.
- **Login starts a clean session for another user.** `CurrentSession::login` and `SessionStore::login` start an
  empty session when the session belonged to another user. *Change:* do not carry data across a user switch.
- **Session revocation records are JSON**, stored with `set_forever`; older integer values still load.
  *Change:* none, but going back to an older release logs out users revoked since.
- **ViewSet filter backends declare their keys.** A backend that reads a key shaped like a lookup on a
  `filter_fields` field (`price__min`) must declare it with `ViewSet::filter_backend_params(&["price__min"])`.
  Any other unknown lookup is a 400, even with a backend mounted. *Change:* declare the keys.
- **MySQL `update().set_expr` reads old values**, as on PG and SQLite: it reorders assignments, and refuses a
  set whose expressions read each other's columns (a swap). *Change:* split a swap into two updates.
- **MySQL `upsert` on a `default_uuid_v7` model with a `unique_together` target is refused**
  (`ExecError::UpsertPkUnreadable`): MySQL cannot read the stored id back. *Change:* upsert on the primary
  key, or insert and read back yourself.
- **Decimal reads.** On MySQL a Decimal from a model column (or a SUM over one) reads back normalised: `12.50`
  is `12.5`; a column with a declared scale below 28 keeps it. On SQLite a SUM or AVG over a Decimal column
  in `fetch_aggregate_dict` is `SqlValue::Decimal`, not `F64`. *Change:* compare values, not strings.
- **Aggregate names.** `aggregate().order_by` refuses a name that is no annotation alias, field, column or
  joined `alias.col` (`QueryError::UnknownField`). `distinct_on`, `group_by` and window keys resolve a field
  name before a column name. *Change:* fix typos; where one field's name is another field's column, the
  field wins.
- **Translation locales are normalised.** `upsert_pool` stores `pt-br` for `pt-BR` and removes other spellings
  of it; the editor and `refresh_overrides_pool` fold the spellings of one locale, the newest row winning.
  *Change:* check rows saved under two spellings before you upgrade.
- **Tenancy: `create-tenant` without `--mode`** on a SQLite or MySQL registry means database mode, so it asks
  for `--database-url` or `--server`. *Change:* pass `--mode schema` in scripts that relied on the old
  default.
- **Tenancy: `manage prune`** runs registry prunables on the registry and tenant ones on every active tenant;
  `--tenant <slug>` or `--registry` runs one side. **`sso-deactivate-idle`** refuses unknown arguments;
  `--tenant <slug>` limits it to one tenant. *Change:* check cron jobs.
- **Tenancy: `purge-tenant --purge-database`** (and the console purge) now drops a MySQL database or deletes a
  SQLite file the operator brought, after refusing one the registry or another tenant uses. *Change:*
  deactivate a tenant instead to keep its database; the URL's login needs the right to drop it.
- **Tenancy: `DISCARD ALL` on borrowed registry connections.** With `max_cached_scoped_pools = 0` and schema
  tenant roles off, a registry connection a tenant borrowed is reset with `DISCARD ALL`. *Change:* move
  session settings your pool sets after connect into the connect options.

### Upgrade from 0.70.x, step by step

1. **Bump the version.** Set every `rustango` entry (dev-dependencies too) to `0.71.0`. No feature was
   renamed or removed.
2. **Fix the build.** Work through the breaking changes above: build, clippy, test.
3. **Migrate on engine v1 and deploy.** Run `cargo run -- migrate` (under tenancy, `migrate`) on a dev copy.
   It writes a new system step in `system/migrations/` (for example
   `0002_create_index_rustango_content_types_natural_key.json`; under tenancy one for the registry and one
   for tenants). For a project whose system chain began before 0.61.4, the step also re-creates framework
   FKs with their `ON DELETE CASCADE`. Commit the files, ship `system/` with the deploy, and run `migrate` on
   every database: production, staging, and restored backups. Under tenancy, v1 migrates active tenants
   only.
4. **Check the environment before you deploy:**
   - `JwtAuth::new` panics at startup unless `RUSTANGO_SESSION_SECRET` decodes (base64) to 32 bytes or more,
     or `auth_routes::Config::session_secret` is set. This is deliberate: it refuses a guessable key.
   - On MySQL the migrate user needs `LOCK TABLES` (step 3 uses it).
   - WebSocket clients on another origin need `WsHub::trusted_origins`.
5. **Stop here, or switch to engine v2** (next section) in a later deploy.

### Staying on engine v1

Engine v1 still works in 0.71.0 on PostgreSQL, MySQL, MariaDB and SQLite. It prints no deprecation warning,
and nothing in this release forces the switch. MariaDB projects must stay on engine v1: engine v2 needs
MySQL 8.0.16+, and every `dbmigrate` verb refuses MariaDB with `MigrateError::UnsupportedServer` before it
writes a table or a file (offline `make`, with no reachable database, cannot tell and writes the file). New
projects from `cargo rustango new` start on engine v2, except `--backend mariadb`.

### Switching to engine v2

The switch is one way: engine v2 never rolls back past the adopt checkpoint. Do it in its own deploy, after
step 3 above reached every database.

1. **Every database at the engine v1 head.** Step 3 above, on every environment. Under tenancy, also bring
   inactive tenants to the head: the v2 fleet migrates inactive tenants by default, and one tenant behind
   the head refuses the whole fleet run.
2. **Run `cargo run -- dbmigrate adopt` once**, against a database of the backend you deploy on (the
   checkpoint is written for that backend). It:
   - writes `<n>_adopt.json` in each migrations folder (under tenancy, `<n>_adopt_registry.json` and
     `<n>_adopt_tenant.json`);
   - removes every engine v1 file in those folders (git keeps them);
   - prints `Not kept (does not run on fresh installs): <file>: data op` (or `callback`) for each v1 data op
     and callback. The checkpoint holds the schema only, so a fresh database no longer gets the rows those ops
     inserted.
3. **Re-add seed data as v2 data steps.** For each "Not kept" line that seeds rows a fresh install needs,
   write a `data_sql` op or a Rust step (`dbmigrate make --data-rust <name>`); data steps run on fresh
   installs by default (`on_fresh: "run"`). Existing databases run the new step too, so make it skip rows
   that are already there.
4. **Commit the checkpoint, the removed v1 files and the new steps together.**
5. **Update scripts, CI, Makefiles and compose files** with the verb map below.
6. **Deploy and run `cargo run -- dbmigrate apply`** on each database, or let boot migrate. Under tenancy run it
   once from the tenancy CLI: it migrates the registry, then every tenant. On boot, `/health` answers 200 and
   `/ready` 503 until the run ends; point readiness checks at `/ready`.
7. **Check the result** with `dbmigrate status` and `dbmigrate check --drift`.

#### Verb map

| Engine v1 (0.70) | Engine v2 (0.71) |
|---|---|
| `migrate` | `dbmigrate apply` |
| `migrate --dry-run` | `dbmigrate apply --plan` |
| `migrate <id>` (go back) | `dbmigrate down --to <id>` (or `apply <id>` to go forward) |
| `migrate zero` | `dbmigrate down <N>` |
| `migrate --fake <id>` | no fake: take a table over with an `adopt_table` or `adopt_column` op |
| `migrate --squash` | `dbmigrate squash <app> <from>..<to>` |
| `makemigrations` | `dbmigrate make` |
| `makemigrations --merge` | `dbmigrate make --merge` (or `make --rebase <id>`) |
| `makemigrations --drop-and-add` | `dbmigrate make --no-rename` |
| `makemigrations --empty <name>`, `add-data-op` | a `data_sql` op, or `dbmigrate make --data-rust <name>` |
| (none) | `dbmigrate make --check` in CI: fails when the models have unwritten changes |
| `downgrade [N]` | `dbmigrate down [N]` |
| `showmigrations`, `status` | `dbmigrate status` |
| `sqlmigrate <id>` | `dbmigrate sql <id>` |
| tenancy `migrate`, `migrate-registry`, `migrate-tenants` | `dbmigrate apply` (registry, then every tenant) |
| tenancy `downgrade` | `dbmigrate down` with `--registry`, `--tenant <slug>` or `--all-tenants` |

On an engine v2 project each v1 verb is refused with `MigrateError::EngineV2`, and the message names the
matching command.

#### A database behind the v1 head

`dbmigrate apply` refuses it with `MV2-E024` and writes nothing, so engine v1 can still migrate it:

1. Check out the commit before the adopt commit and build it.
2. Run `cargo run -- migrate` against that database (under tenancy, `migrate` for the registry and active
   tenants).
3. Check out the adopt commit again, build, and run `cargo run -- dbmigrate apply`.

A database whose framework tables differ from the checkpoint is refused with the same advice: run `migrate`
from the commit before adopt, which also repairs old FK `ON DELETE` actions. A database that differs from the
checkpoint in your own tables is refused with `MV2-E023`: fix the table, or pass `--accept-drift <reason>`.

#### Rolling back at the switch

Engine v2 never rolls back into engine v1. A `down` whose plan reaches the adopt checkpoint is refused as a
whole with `MV2-E022`, and nothing is rolled back. To undo everything since the switch, run
`dbmigrate down --to <adopt id>`: it rolls back the files after the checkpoint and keeps it (add `--cascade`
when other apps' files depend on it). `down N` does not count the checkpoint as a step. To go back to engine
v1 itself, restore a backup and the commit before adopt.

#### What is left over

`adopt` leaves the v1 ledger tables (`__rustango_migrations__`, `__rustango_system_migrations__`) and the
`system/migrations/` folder alone. Engine v2 never writes them. It reads the v1 ledger only while that
database still has an adopt checkpoint to apply, to check the database reached the v1 head. Keep them until
every database, backups included, has applied the checkpoint. If you drop the v1 ledger first, `apply` sees
tables no ledger owns and refuses (`MV2-E025`). After that, rustango does not need them: you may drop the two
tables and delete `system/migrations/`. Nothing drops them for you. Under engine v2 the framework tables live
in system apps with their own ledger, `__rustango_system_v2`.

A Dockerfile made by an older `cargo rustango new` copies `system/` into the image, with a comment about
`migrate`. Engine v2 does not read `system/`, so drop that `COPY` line when you delete the folder. New
projects get a Dockerfile that copies only what their engine reads.

#### Postgres extensions under tenancy

On the first fleet run, engine v2 moves relocatable extensions from `public` to a new `extensions` schema
and sets the database `search_path` to `"$user", public, extensions`. This runs only when `public` holds a
relocatable extension, or `extensions` holds one and the path is not set yet; otherwise nothing runs and no
rights are needed. When it runs it needs the extension owner or a superuser; without it the run stops and
names the statement to run. Registry sessions opened before the move keep the old path until they
reconnect. A registry file's `create_extension` installs into `extensions`; any other `schema` is refused
under tenancy. A tenant schema named `extensions` is refused at provisioning and by the fleet.

#### Rights engine v2 may need

- Resume ends the DDL session a killed run left. A migrate role ends its own sessions without extra rights.
  To end another role's session, PG needs `GRANT pg_signal_backend, pg_read_all_stats TO <migrate role>` and
  MySQL `GRANT CONNECTION_ADMIN, PROCESS ON *.* TO <migrate user>`. Without it, resume stops with an error
  naming the grant.
- Under tenancy, a separate migrator login needs `CREATE` on the database, `CREATE` on schema `public` (PG
  15+) and `CREATEROLE` while schema tenant roles are on. The database owner also runs
  `REVOKE TEMPORARY ON DATABASE <db> FROM PUBLIC`.
- Database-mode tenants can migrate as `RUSTANGO_TENANT_MIGRATOR=user:password`. The tenant login then keeps
  rows only and `SELECT` on the ledger. On Postgres the migrator becomes owner of the tenant's objects
  (`REASSIGN OWNED`; it needs `GRANT <login> TO <migrator>` or superuser), and a tenant login that owns its
  own database is refused: `ALTER DATABASE <db> OWNER TO <migrator>`. On MySQL the migrator needs `SELECT`
  on the `mysql` schema and the table rights `WITH GRANT OPTION`, and a tenant login with database-level
  writes refuses the run: grant it table-level privileges.

#### How engine v2 behaves differently

- `make` puts contract ops (drops, renames, NOT NULL on an existing column, narrowing alters) in a second
  file with `phase: contract`; under tenancy it waits until every tenant reached its expand head.
  `--no-split` keeps one file.
- `make` refuses a table or column that goes while one like it comes: pass `--rename` to keep the rows, or
  `--no-rename` to drop and create.
- Under tenancy, `make` writes registry models to a registry file and tenant models to a tenant file.
- `down --to <id>` rolls back only the target's descendants; descendants in other apps need `--cascade`.
  `apply <id>` applies that file and its ancestors only. A bare id several apps have needs `<app>:<id>`.
- DDL units run with a lock timeout (5 s by default): a PG `CONCURRENTLY` build or a MySQL `ALTER` that waits
  longer fails, and the next run resumes it.
- SIGTERM or Ctrl-C during `apply` or a boot migrate finishes the unit in flight, records `stopped` and exits
  non-zero; the next run resumes.
- Boot no longer gives up after `[server] migrate_lock_timeout_secs` (engine v1 only now): a replica waits
  while the lock holder's heartbeat is fresh and exits after `[migrate] boot_stale_after_secs` (120 s)
  without one. Under tenancy `fleet_parallel` is 1 by default; raise it so a long rollout fits your deploy
  timeout.
- The fleet migrates inactive tenants too; pass `--active-only` (or `fleet_active_only = true`) for the v1
  set. A failed tenant answers 503 (`TenancyError::Maintenance`) until a run applies it; operator commands
  (`purge-tenant`, `flush`, `dumpdata`, …) still reach it.
- Inside a data step, `&Pool` queries fail with `ExecError::InMigrationStep`, and `databases::get` /
  `default` return `None`: a step writes only through its own context.
- A project file may not create, alter, drop or rename a `rustango_*` table (`MV2-E034`); declare it with
  `extern_table` to point an FK at it.
- `make` creates `generic_m2m` pivot tables. If you made one yourself, add `auto_create = false` to the
  relation.
- The tests `make --data-rust` writes call `testing::at_url(&url, ...)`, which builds each test on a scratch
  database (needs `CREATE DATABASE` on servers).
- Tenancy `startapp --with-bootstrap-migration` is refused on an engine v2 project; drop the flag.

### Other things to check

- **A `DatabaseCache` on schema-mode tenants.** `DatabaseCache::ensure_table` runs `CREATE TABLE`, which the
  tenant login role cannot do. Build the cache once on the registry pool (`pools.registry_pool()`), where
  `ensure_table` works, and give each tenant a `CacheScope::for_tenant` view of it. In database mode the
  cached values then live in the registry database.
- `EtagLayer` no longer answers 304 to a response that sets a cookie, and `cache_page` skips storing a page
  whose session cookie is being set, so pages that render a session CSRF token are no longer shared.
- A `Cache` that wraps another should forward the new `Cache::replace`; the default is `exists` then `set`,
  which can race.
- `dispatch_email` adds a `Message-ID` header to a queued email that has none.
- The `Org` and `Operator` admin forms show `created_at` read-only.
- `migrate --squash` names its file `<n>_squashed` when the generated name is one it replaces.

## 0.70.0

- A write body or form value holding a NUL byte now answers 400 on every backend (admin, ViewSet, `CreateView`, `UpdateView`, `FormView`, `ListView` bulk actions, operator console forms, media JSON bodies, string keys in the URL); MySQL and SQLite used to store it. A JSON, array or hstore value with a `\u0000` escape is refused as a field error. The filter 400 message now reads "a value must not contain a NUL byte".
- An admin inline row edit or delete refused by its hook on the locked row now answers 403 and rolls the parent edit back.
- On MySQL, new `now()` column defaults (and new migration ledger and i18n tables) are `(UTC_TIMESTAMP(6))`. An existing column keeps `CURRENT_TIMESTAMP(6)`; alter it if rows rely on the default under a non-UTC session.

## 0.69.0

- A ViewSet update that moves its row out of a queryset scope or the "view" hook now answers 403 and writes nothing, where it answered 204. Template `CreateView` and `UpdateView` do the same, and `CreateView` runs your "add" hook.
- A model with a hand-written `ModelEntry` audited only on a pool can no longer be edited through `UpdateView` or a ViewSet when it has a queryset scope, a "view" or a "change" hook: the write needs an in-transaction audit.
- A Postgres array mixing element types (other than NULL), or with only NULL elements, is refused with `ValueNotSupportedInDialect`; build it from one type.
- The database job queue writes `locked_at` from the database's clock (`UTC_TIMESTAMP(6)` on MySQL) and the reclaim compares against it. A job that waits on `ctx.stopping()` now also wakes when its lease is lost; check `ctx.lease_lost()` to tell it from a shutdown.
- An admin create or edit (inline rows too) that the "view" hook would hide from its author now answers 403 and writes nothing.
- On MySQL `now()` is `UTC_TIMESTAMP(6)`, not `NOW(6)`. A query that relied on session-local time should bind the instant it means.

## 0.68.0

- Branch on `pool.dialect().kind()` (a `DialectKind`) instead of `dialect().name() == "sqlite"`. `DialectKind` is a closed enum, so a match on it with no `_` arm fails to build when a backend is added.
- `user_roles_qs_pool` returns an error for a role whose `data` is not valid JSON, where it used to substitute `{}`. `ensure_tag` no longer renames an existing tag when two calls race.
- `CompiledStatement { sql, params }` no longer builds and `stmt.params` no longer reads: use `CompiledStatement::new(dialect, sql, params)?` and `stmt.params()`. `sql` stays a public field.
- A Postgres array bind of an element type other than i16/i32/i64/text/bool/uuid now returns `ValueNotSupportedInDialect` where it panicked.
- Generic helpers can bound `T: DecodeModel` instead of the eight `Maybe*` / `LoadRelated` traits; the old bounds still work.
- `expected StorageMode, found &str` / `expected BackendKind, found String`: `Org.storage_mode` and `Org.backend_kind` are enums now. Assign `StorageMode::Schema`, compare with `== StorageMode::Database`, and filter with `Org::storage_mode.eq(StorageMode::Database)` or `.is_in([..])` (a string no longer builds). Struct literals and `Debug` output change the same way.
- `no method named as_str found for enum StorageMode`: import the trait, `use rustango::core::TextEnum as _;` (or `rustango::prelude::*`). `no function parse found`: use `StorageMode::from_db(s)` or `s.parse::<BackendKind>()`; the error is an `UnknownVariant` (`?` turns it into `TenancyError::Validation`).
- Reading an org row whose stored value is not a known spelling (case and spaces count) is now an error for that tenant; `pg`, `postgresql`, `mariadb` and `sqlite3` still read. Run `manage check-tenants` after upgrading and `repair-tenant` on what it lists.
- `Auto::require()` returns the key or `UnsavedRow`; use it in place of `id.get().copied().unwrap_or_default()`, which reads `0` for a row never saved. `UnsavedRow` converts into `ExecError`; add a `From<UnsavedRow>` to your own error type to use `?`.
- `JwtBackend::issue_for_user` / `issue_for_tenant_user` now return `Result<String, UnsavedRow>`: add `?` or `.unwrap()` at the call.
- `AuditEntry: From<AuditLog>` is now `TryFrom<AuditLog>` (error `UnsavedRow`): use `AuditEntry::try_from(row)?`.
- A model-level `save` on an audited model whose key is unset now returns `ExecError::UnsavedRow` instead of reading the key as `0`.
- New variants of a `TextEnum` need two releases on a running system: first the code that reads them, then the code that writes them.
- `atomic_immediate` is removed: call `atomic`, which begins SQLite blocks with `BEGIN IMMEDIATE`.
- Inside an `atomic` block on `t.pool()`, `t.conn()` now returns the block's connection: its writes roll back with the block, and ORM calls on the pool return `NestedAtomic` until `t.pool()` is called again. `t.pool_conn()` and `t.into_conn()` there return `TenancyError::Exec(ExecError::InAtomic)`: use `t.conn()`, or move the work out of the block.
- `AtomicOptions::deferred()` on a nested block is refused with `InAtomic`, like an isolation level.
- `on_commit` callbacks now run on their own task after the COMMIT. They keep the framework task-locals (audit source, timezone) they had when queued; capture your own `task_local!` values in the closure.
- A `DatabaseCache` on the pool of an open `atomic` block now queues its writes until the block ends and refuses `incr`, `add`, `ensure_table` and `drop_table` (`CacheError::Refused`). Give the cache its own pool to use those inside a block.
- With `atomic_requests` on, mount `JwtAuth::router()` with `server::Builder::auth_routes(..)` instead of merging it into `.api()`.

## 0.67.0

- `get_or_create_tx` runs `create_fn` in a savepoint and, on a unique violation, returns the existing row with `created == false` instead of the error (PG still returns an error: the unique violation under repeatable read, a serialization failure (40001) under serializable).
- Inside `atomic(&pool, ..)`, `&pool` reads, raw SQL and DDL now run on the block's transaction: they see its uncommitted rows, and on MySQL and SQLite one snapshot for the whole block. On PG a failed read or raw statement there (a caught `nowait`, a probe of a missing table) aborts the block with `AtomicAborted`: wrap such a step in a nested `atomic`. Drop the `TxGuard` before such a call and do not `join!` two of them, or they return `NestedAtomic`. Code that relied on a read seeing only committed data must move it outside the block.
- In a MySQL block, `run_ddl_idempotent` (and the `ensure_table` helpers built on it) returns an `sqlx::Error::Protocol` with the refusal message; in any block a non-atomic migration returns `ExecError::InAtomic`. Run them before or after the block. Raw SQL that commits makes the block return `AtomicEndedEarly` at its end.
- `iterator()` inside a block must be ordered by the primary key (or not ordered) and select the primary key; otherwise it returns `InAtomic`.
- Audit, fixture, ViewSet, admin, media and SSO writes made inside your `atomic` block now roll back with it. Registry changes (operators, tenant edits, host claims) and `DatabaseCache` still commit on their own; on SQLite they wait for the block.
- `atomic_immediate` is deprecated and goes in 0.68.0: `atomic` now does the same; replace the call.
- SQLite `atomic` takes the write lock at `BEGIN`: other writers wait for the whole block, so keep blocks short. Read-only blocks now wait behind writers too, and an `atomic` block on a read-only SQLite database fails at `BEGIN`: read there without `atomic`.
- Serialization failures inside a block differ per backend: PG 40001, MySQL 1213/1205 (which end the block), SQLite `SQLITE_BUSY`.
- `ExecError` gains `InAtomic` and `InvalidTxSetting`: map them where you turn errors into responses.
- `debug_router()` is now `debug_router(access)` and `metrics_router(reg)` is `metrics_router(reg, access)`. Pass `RouteAccess::superuser()` (with `tenancy`), or `RouteAccess::allow_anonymous()` for an internal port or your own auth layer.
- A ViewSet create now answers 403 and writes nothing when the new row would be outside its queryset scopes or hidden by the "view" hook. A create that only a global scope or filter backend hides still succeeds and now echoes `{"<pk>": …}` instead of an empty body.
- A ViewSet bulk create reports a validation error on a later entry before an FK refusal on an earlier one.
- Admin lists of tables passed to `skip_count_for` no longer show `list_filter` facets or date-hierarchy buckets (the breadcrumb stays). Leave a table out of `skip_count_for` to keep them.
- `save_uploads` returns `UploadError::BodyTooLarge` when the body passes axum's request limit (it was `Parse`): map it to 413. `sanitize_filename` and media keys cut names to 100 bytes.
- Schema-mode tenants: `max_cached_scoped_pools` defaults to 16 (was 64), `scoped_pool_max_connections` (the queries pool) to 3 (was 8), and the held pool behind `Tenant::conn` has its own knob, `scoped_held_pool_max_connections`, default 1 (was 8). Per tenant and process one request at a time holds a connection; a second waits up to `database_pool_acquire_timeout`, then gets a 503 (`TenancyError::TenantConnBusy`). Prefer `TenantScope` / `t.pool()`, or raise the knob. Pools you keep outside the cache, such as a job queue per tenant, are not in the 64. `TenantPoolsConfig` struct literals without `..Default::default()` need the new field.
- Template views now run your `register_queryset_scope!` scopes and the "view", "change" and "delete" hooks. Rows they hide disappear from those pages (404) and lists; a `delete_selected` that includes a row the "delete" hook refuses is a 403. A list whose "view" hook would scan more than 2,000 rows is a 400: narrow it, use a queryset scope, or raise `ListView::view_hook_scan_cap`. Create and update forms answer an FK to a hidden target row with a form error.
- Removed (deprecated since 0.63 and earlier): `register_tx_action` and `register_tx_action_with_perm` on `admin::Builder` and `TenantAdminBuilder`, and `admin_register_tx_action*` on `server::Builder` (use `register_action` / `admin_register_action`, whose handler takes an `ActionCtx`: `ctx.tx()`, `ctx.pks()`); `admin::AdminTxActionFn`; `register_admin_object_permission!` (use `register_object_permission!`); `register_admin_queryset!` (use `register_queryset_scope!`); `BoundedDmlReason::SetOperation` (match `QueryError::SetOperationDml`); `i18n::timezone::activate`, a no-op (use `with_offset`); `media::router::media_router`, which refused every request (use `media_router_with(manager, authorizer)`); `DistributedLock::for_tenant` and `scoped` (use `CacheScope::for_tenant(cache, &tenant).locks()`, or put the namespace in the lock name); `ScopedCache::for_tenant` (use `CacheScope::for_tenant(cache, &tenant).app()`); `tenancy::server::run`, which skipped the `[security]` / `[server]` layers (serve through `manage::Cli` or `server::Builder`).
- Tenant cache keys: the pre-0.64 keys (`lock:tenant:<ns>:<name>`, `idem:<sha>` and the bare page counter) are no longer written, read or purged, and `IdempotencyLayer::legacy_keys` is gone. Deploy 0.64 or later to every node first: a lock, idempotency answer or page counter written by an older version is ignored, so a request in flight across the switch can run twice.

## 0.66.0

- Schema tenants now log in as their own roles. Before deploying: `ALTER ROLE <registry login> CREATEROLE`, set `RUSTANGO_TENANT_ROLE_SECRET` (same base64 key on every process; required on the prod tier), let these roles through `pg_hba.conf` (and PgBouncer `auth_query`), then run `ensure-tenant-roles`. Tenant code can no longer read registry tables or other schemas through a tenant pool, nor create anything through it (tables, triggers, functions, temp tables) or truncate: run DDL in migrations, or at runtime through `pools.ddl_pool(&org)` (for example `DatabaseJobQueue::ensure_table_pool`); manage verbs use the registry login. The registry login revokes TEMP on the database and CREATE on its schemas from PUBLIC; on Postgres 14 and older, where `public` belongs to the superuser, run `REVOKE CREATE ON SCHEMA public FROM PUBLIC` as the owner or boot refuses, and give other roles that need temp tables their own `GRANT TEMPORARY`. `max_cached_scoped_pools = 0` is refused with roles on. Behind PgBouncer each tenant role gets its own server pool: cap `max_db_connections`. To rotate the secret, keep the old value in `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` until `ensure-tenant-roles` has run. To keep the old shared login, set `TenantPoolsConfig::schema_tenant_roles = false`.
- `TenantPoolsConfig` has a new public field, `schema_tenant_roles`: a struct literal without `..Default::default()` needs it.
- The `sessions` feature now depends on axum (for `SessionLayer`). Under tenancy, mount `SessionLayer` inside the tenant router, or call `.allow_global()` where no tenant context exists; otherwise those requests get 503.
- A user keeps at most 100 sessions (`sessions::MAX_SESSIONS_PER_USER`); a login past it ends the oldest.
- The warning about a forwarding header with no trusted proxy now logs under `rustango::real_ip`, not `rustango::rate_limit`: update log filters that keep it.
- `SessionStore::load` treats ids containing `:` as unknown: the per-user index and revocation keys share the session key space.
- `PgJobQueue::ensure_table_pool` adds a `unique_key` column and a unique `(name, unique_key)` index to `rustango_jobs`; run it (or the same DDL) before using unique keys.
- `BodyLimitLayer` and `RequestTimeoutLayer` gain a private field: build them with `new(..)`, not a struct literal.
- `_http_layers` turns on axum's `matched-path` feature, which the route caps key on.
- S3 and Azure failures with an HTTP status are now `StorageError::Status` instead of `Io`; the message is unchanged. Match `Status` (or call `http_status()`) where you matched `Io` for these.
- `passkey::RegistrationOutcome` gains `user_verified` and is now `#[non_exhaustive]`: build it only through `verify_registration`.

## 0.65.0

- The deprecated items and the old tenant lock / idempotency key fallback that 0.64.0 announced for removal in 0.65.0 are still here; they go in 0.66.0. Deploy 0.64 or later everywhere before 0.66.0.
- M2M `add()` returns the driver error when a unique key other than the `(src, dst)` link refuses the row (it used to return `Ok` with nothing written).
- `QuerySet::reverse()` now swaps an explicit `NULLS FIRST`/`LAST`, keeps each `distinct_on` group's row (it matches `last()`), and also flips an `order_by` added after it; `reorder`, `unordered` and `replace_order_by` reset it.
- Every template model view now panics at mount until it says who may use it. Add `.allow_anonymous()` to public pages and to pages behind your own auth layer; with `tenancy`, gate writes with `.permissions_for_model()` (`add` / `change` / `delete`) or `.login_required()`. `permissions_for_model()` gates GET too: List/Detail need `view`, and the Create/Update/Delete form and confirm pages need their own codename; a `ListView` with `bulk_actions(true)` needs `view`, `change` and `delete` for its POST.
- A `ViewSet` (or `#[derive(ViewSet)]`) with open writes panics at mount instead of warning: add codenames for create, update and destroy, or `read_only` / `allow_anonymous`.
- Codename and login gates on a fixed-pool `router(..)` now refuse (403) a credential bound to a tenant; on a `tenant_router` they refuse one bound to another tenant or to none. Use `tenant_router` for tenant users.
- New registry table `rustango_used_jti`: run `migrate` before deploying. Until it exists the tenant admin refuses impersonation (it fails closed). `impersonation_jti_store(..)` still overrides it; an in-memory store now logs a warning.
- `ModelSchema` and `ModelSchemaParts` gain `access`: add `access: None` to struct literals. Models of your own stay open unless you declare `access`.
- A ViewSet or template view whose field lists name a credential column (`password_hash`, `database_url`, `client_secret`, TOTP secrets, sealed fields) panics at mount: drop the column, or serve it from a handler of your own (a ViewSet over `rustango_users` can no longer create users, whose hash is required). A column that only looks like one by name takes `#[rustango(secret = false)]`.
- `ListView` answers 400 past offset 10 000 (`.max_offset(0)` lifts it); the admin list and audit log past 100 000.
- A machine clock before 2024-01-01 now rejects tokens, sessions and signed values instead of accepting them; `signing::TimestampSigner::sign` no longer panics on such a clock.
- Inside an `atomic` block, `get_or_create` / `update_or_create` roll back `create_fn`'s writes when it returns an error (before, MySQL and SQLite kept them).

## 0.64.0

- Resource caps, all configurable: `FileCache` keeps 100 000 entries / 1 GiB and drops the oldest; `DatabaseCache` purges expired rows every 256 writes; `/refresh` allows 30 per user per minute (429 past it); a full `InMemoryJtiStore` (1 000 000) refuses refreshes and revocations; ViewSet lists answer 400 past offset 10 000; tenant pool builds past 16 at once or 600 a minute answer 503; `/ready` answers are reused for 1 s; the server holds 10 000 connections (`RUSTANGO_MAX_CONNECTIONS`); a recursive media listing over 100 000 collections is a 400. `0` lifts most caps.
- `auth_routes::Config` gains `refresh_per_minute` and `TenantPoolsConfig` gains `max_concurrent_pool_builds` / `max_pool_builds_per_minute`: add `..Default::default()` to struct literals. `TenantRejection` and `DatabaseTenantRejection` gain `Busy` and are `#[non_exhaustive]`; `TenancyError` gains `PoolBusy`.
- `tenancy::server::run` is deprecated (removed in 0.66.0): it skips the `[security]` / `[server]` layers. Serve through `manage::Cli` (`run-server`) or `server::Builder`.
- HMAC clients of a path-prefix tenant sign the full URL path, prefix included (`/acme/webhooks`), as they see it.
- Tenancy apps: `[admin] read_only_tables` now makes those tables read-only in the tenant admin, and `allowed_tables` hides the others. Check both lists before you deploy.
- `RouteConfig::operator_session_ttl` now ends operator-console sessions; its default is 12 h (it said 7 days and did nothing). Values above 12 h are cut to 12 h.
- `tenancy::manage::run` no longer serves `run-server`: serve with `manage::Cli::new().tenancy()`.
- `RouteConfig::basic_auth_realm` and `ServerConfig::operator_show_only` are gone: delete them from struct literals. `JtiBlacklist::end_session` returns a `bool` (`#[must_use]`).
- `makemigrations` refuses a renamed table (a dropped table beside a new one with the same columns). Write the `RenameTable` it names in a `makemigrations --empty` file, or pass `--drop-and-add` to drop the old table on purpose.
- `Dialect`'s `drop_foreign_key_sql`, `drop_check_constraint_sql`, `drop_unique_index_sql`, `add_unique_constraint_sql` and comment statements take a `sql::TableTarget`: pass `TableTarget::bare(table)` where you passed `table`.
- `migrate <target>` refuses a target an applied squash replaces; target the squash instead. `unapply` / `unapply_force` refuse a migration that is not in the ledger (they used to run its inverse anyway).
- The deprecated items announced as removed in 0.64.0 (`register_tx_action*`, `register_admin_object_permission!`, `register_admin_queryset!`, `BoundedDmlReason::SetOperation`, `i18n::timezone::activate`, `media::media_router`) are still here; they go in 0.65.0.
- `find_or_provision_member` (deprecated) now enforces a tenant provider's rules, and with a shared or admin key it only links, never provisions. Move to `sso::policy::admit`.
- `server::Builder` refuses to start, and `check --deploy` errors, when a registered model has a sealed (`EncryptedString`) field and `RUSTANGO_SECRET_KEY` is unset outside the dev and test tiers (`sso` registers one). Set the key; it used to panic at the first write.
- `Cache` gains `delete_prefixes(&[&str])`, defaulting to one `delete_prefix` per prefix. A cache wrapper should forward it so the backend can batch.
- Path-prefix tenants: app routes now see the path without the prefix (`/about`, not `/acme/about`). Drop routes you registered under `/{prefix}/…`; read the prefix from the `TenantPathPrefix` extension or the full path from `OriginalUri`.
- `Cache` gains `delete_prefixes`, defaulting to one `delete_prefix` per prefix. A cache wrapper should forward it so the backend can batch.
- On MariaDB a `NOT NULL` generated column is now created nullable (MariaDB has no `NOT NULL` there); MySQL, PostgreSQL and SQLite keep it.
- New tenant table `rustango_sso_landing_rules`: run `makemigrations` and `migrate`. Until then sign-ins land as before.
- Tenant keys of the app cache, locks, idempotency, page cache, `KeyBy::Tenant` rate limits, sessions and flag overrides move to `tenant:#org:<id>:<slug>:<area>:<rest>`; login throttle, lockout and MCP key-cache keys do not. Tenant app (`ScopedCache`) entries move to the `app` area and miss once; rename keys if you use it as a durable store. Page-cache and `KeyBy::Tenant` counters restart once; sessions and flag overrides keep their keys.
- Tenant locks move to `tenant:<ns>:lock:<name>` and idempotency entries to `tenant:<ns>:idem:<sha>`. Until 0.65.0 this release also takes the old lock key and reads and writes the old idempotency entries and markers, so a 0.63 and a 0.64 pod never run one request or job twice; deploy 0.64 everywhere before 0.65.0. The purge cannot reach the hashed old idempotency copies; they expire with their TTL.
- A global key name (app, lock, idempotency, page, rate limit, session, flag) starting with `tenant:` or `~` is stored with a `~` in front, so it can never land in a tenant's keyspace or its 0.63 lock key.
- Tenant idempotency entries take 2x cache memory and twice the round trips until 0.65.0 (the 0.63 copy). Once every pod runs 0.64 and one TTL has passed, `IdempotencyLayer::legacy_keys(false)` drops the copy.
- During a rolling deploy, `KeyBy::Tenant` limits count per version (a tenant has two budgets), and a page invalidation on a 0.63 pod is not seen by 0.64 pods until the entry's TTL. A 0.64 invalidation also bumps the 0.63 counter. The purge cannot reach the 0.63 idempotency copies and page counters; they keep their TTL.
- `CacheScope::global(root).app().clear()` (and a global request's `app().clear()`) returns `CacheError::Refused`: it would wipe every tenant. Call the root cache's `clear()` if you mean it. `CacheError` gains `Refused`.
- `ScopedCache::for_tenant`, `DistributedLock::for_tenant` and `DistributedLock::scoped` are deprecated (removed in 0.66.0): use `CacheScope::for_tenant(cache, &tenant).app()` or `.locks()`; for `scoped`, put the namespace in the lock name.
- `Org` is `#[non_exhaustive]`, so `Org { .. }` literals and `..testkit::org()` no longer compile outside rustango. Use `let mut o = Org::new(slug); o.field = …;` or `testkit::org_with(|o| o.field = …)`. Fields stay public.
- Jobs can override `Job::run_with(&self, ctx: &JobCtx)` to read the job id, attempt and stop signal; jobs with only `run` need no change.
- Without the `tenancy` feature, a ViewSet with `permissions(...)` codenames now panics at mount (it answered 403 to every gated request). Put your own auth layer in front and use `allow_anonymous`, or `read_only`.
- `startapp --into <dir>` now means `src/<dir>/`, in the tenancy CLI too (it used to be relative to the project root). Run it from a workspace member's directory instead of `--into crates/web`.
- `RUSTANGO_OPERATOR_IMPERSONATION_TTL_SECS` is now applied; a value that is not a whole number of seconds of at least 1 stops the server.
- `soft_delete` / `restore` (and `_on`) take `&mut self`: make the binding `mut`. They now set the soft-delete field on success.
- `save()` on a PK with no row returns `ExecError::Driver(sqlx::Error::RowNotFound)` instead of `Ok(0)`. Call `insert` for a new row with a manual PK.
- Inside `atomic(&pool, …)`, ORM writes given the same pool now join the block and roll back with it. A write while you hold `tx.lock()` returns `NestedAtomic`: drop the guard first. Reads on the pool still do not see the block's uncommitted writes.
- `bulk_upsert_pool` / `bulk_insert_or_ignore_pool` with every `Auto` PK set now write the PK (it was dropped and the rows inserted again); a mix of set and unset is refused.
- A filter, search or autocomplete value with a NUL byte now gets a 400 on MySQL and SQLite too (it matched nothing). An admin computed-field `link` that is not a `/` path or an `http(s):` URL renders as plain text.
- `migrate` with a regenerated system chain (no `system/migrations/` shipped) now stops when a framework column differs from the framework schema (nullability, `max_length`, DEFAULT, UNIQUE, ON DELETE) and lists each one; it used to mark the chain applied. Fix the columns by hand, or ship `system/migrations/`, then rerun.
- `.aggregate().annotate(..)` with no `.values()` / `.group_by()` now returns one summary row. For a row per record with its columns, call `.annotate(..)` on the queryset.
- `flip_order_by()` under `distinct_on` flips only the DISTINCT ON keys.
- An empty `IN` list no longer returns `SqlError::EmptyInList`; it matches no row (`NOT IN`: every row).
- `where_raw`, `where_(Q::..)` and their nested predicates now fail at `compile()` with `UnknownField` / `TypeMismatch` on a bad column or value type. `Q` takes column names (`author_id`, not `author`).
- On SQLite, `LIKE` against a column or expression returns `OpNotSupportedInDialect`; match a literal pattern instead.
- `refresh_from_db` and `fresh` now find a row outside the model's global scopes.

## 0.63.0

- `dumpdata` now errors on a cell it cannot decode (a column whose type no longer matches the model) and on NaN or infinite floats; it used to write `null`. Fix the column or `--exclude` the model. A `dumpdata -o` file is now owner-only on Unix.
- Creating or editing a tenant with a port but no host or path prefix is refused (a create with an apex set gets `<slug>.<apex>` instead). Give it a host, or set `RUSTANGO_TENANT_PORT_ROUTING=1` if your app mounts `PortResolver` on its own listeners.
- Existing port-only tenants lose their links (first-admin mail, console handoff, SSO example) and `check --deploy` names them: give each a host or a path prefix, or set `RUSTANGO_TENANT_PORT_ROUTING=1`.
- MCP notifications take a `&TenantSlug`: `notify_*_list_changed`, `notifications::subscribe`, `frame_visible`, `grant_skill_pool` and `revoke_skill_pool`. `McpAgent` gains `org_id`, and `ScopedFrame::tenant` holds `TenantSlug::namespace()`. `JwtLifecycle::revoke` returns `false` when the store did not record it; `try_revoke` says why. `mcp::cancel` takes a `&TenantSlug`.
- `passkey::verify::cose_es256_key` returns `passkey::Es256Key` instead of `p256::ecdsa::VerifyingKey`; read the point with `Es256Key::to_sec1()` (65 bytes, `0x04 || x || y`). An off-curve point is now refused when a signature is verified, not when the key is read.
- Under nextest, `testkit::matrix::Backend::pool` connects to `<db>-s<slot>` (created on first use), not to the URL's database. A test that re-reads `DATABASE_URL`/`MYSQL_TEST_URL` to reach the same tables should call `Backend::url()`. The database user needs `CREATE DATABASE` rights.
- A `#[rustango::main]` fn now returns `std::process::ExitCode`; its async body's return type must implement `Termination`, as `main`'s does. A caller that used the fn's return value now gets that `ExitCode`.
- `cargo rustango new --features mcp` needs `--template tenant`; the api and fullstack templates refuse it. A project scaffolded before can drop its `/mcp` mount: it could not authenticate an agent.
- `FeatureFlags` write methods return `Result<(), CacheError>`; add `?` (or handle the error) where you call `enable`, `disable`, `clear`, `set_percentage`, `enable_for_user` or `disable_for_user`.
- When tenant resolution fails, a request carrying an `Idempotency-Key` gets `503` instead of running unkeyed. With no context mounted, or when no tenant matched, it is keyed globally, as before.
- Requests the Builder's unresolved router serves are marked `Global`, so `CachePageLayer` on that router now caches them.
- `LoginScope::Tenant`, `TenantBasic`, `TenantApiKey` and `TenantAgent` take a `TenantSlug`, not a slug, and exist only with `tenancy`. Tenant login counters and account locks reset once.
- `KeyBy` is `#[non_exhaustive]` and gains `Tenant`: add a `_` arm to a `match` on it.
- `CacheScope::from_request` returns `None` when no tenant context is mounted: a single-db app uses `SessionStore::new(root)` and `FeatureFlags::new(root)` directly.
- Tenant SSO login limits are keyed by org id, so they reset once.
- A tenant or bare-admin SSO sign-in started with a safe `?next` (the login page passes its own on) lands there, not on the admin home. The bare admin's gate now redirects to `{prefix}/login?next=<page>`, and its password login honours that `next`.
- Object-permission hooks on any tenant route of the Builder now see the routed tenant, so a credential for that tenant resolves to its user, not `Anonymous`. The credential must carry the tenant's `TenantSlug` (org id and slug): an app-built `Principal` with only a slug, and no `TenantSlug` next to it, is `Anonymous` there.
- Under tenancy, scope `SessionStore` and `FeatureFlags` per request with `.for_tenant(&TenantSlug::of(&t.org)?)`. Scoped keys live under `tenant:#org:<id>:<slug>:`, so existing sessions log out and per-user overrides must be set again, once. Global flags, percentages and single-db keys are unchanged.
- `rustango::bulk_actions` and `RustangoError::BulkAction` are gone; nothing in the framework ran them. Use the admin's `actions = "..."` or `ListView::bulk_actions(true)` with `tenant_action(...)`.
- The crate-root `rustango::auth_backends` (`Credentials`, `Principal`, `AuthBackendChain`, `RemoteUserBackend`) is gone. Implement `tenancy::auth_backends::AuthBackend`, which `require_auth` runs.
- `mcp::pagination` is private; the MCP `*/list` handlers still paginate. Use `rustango::pagination` in your own endpoints.
- `Dialect` is sealed: only rustango's PostgreSQL, MySQL and SQLite dialects implement it, so a downstream `impl Dialect` no longer compiles (none could reach a `Pool`). Calling its methods is unchanged.
- `InsertReturningPool` is hidden from the docs: it is plumbing for the derive and may change without notice.
- Bulk admin actions: move from `register_tx_action(t, n, |tx, pks| …)` to `register_action(t, n, ActionPerm::Change, |mut ctx| …)` and use `ctx.tx()` / `ctx.pks()`. The old methods still work, are deprecated and are removed in 0.65.0.
- `ModelFormError::Database`'s `Display` is now `database error`. Log the error with `{:?}` or its `source()` to keep the driver detail.
- `register_admin_object_permission!`, `register_admin_queryset!`, `BoundedDmlReason::SetOperation`, `i18n::timezone::activate` and `media::media_router` stay deprecated one more minor and are removed in 0.65.0.

## 0.62.0

- Two-part JWTs (pre-0.57.5 shape) are refused and `JwtBackend::issue*` mint standard three-part tokens. Admin session, TOTP-pending, passkey challenge and OAuth2 flow cookies change format, and password links get a new scope value: those in flight end once. `tenancy` now enables the `jwt` feature.
- Model writes take a `rustango::sql::Pool` everywhere, and the PgPool-typed functions that had a `Pool` twin are gone. Pass `&pool.clone().into()` (or keep a `Pool`) where you held a `PgPool`:

  | Before (0.61) | After (0.62.0) |
  |---|---|
  | `m.save(&pg)` / `m.save_pool(&pool)` | `m.save(&pool)` |
  | `m.insert(&pg)` / `m.insert_pool(&pool)` | `m.insert(&pool)` |
  | `m.delete(&pg)` / `m.delete_pool(&pool)` | `m.delete(&pool)` |
  | `m.upsert(&pg)`, `M::bulk_insert(rows, &pg)` | `m.upsert(&pool)`, `M::bulk_insert(rows, &pool)` |
  | `m.save_on(&mut *conn)` on an audited model | `m.save(&pool)`, or `m.save_tx(&mut tx)` |
  | `m.save_on_with(conn, src)` | `audit::with_source(src, m.save(&pool))` |
  | `ViewSet::router_pool(p, pool)`, `MediaManager::new_pool` (deprecated, still compile) | `router(p, pool)`, `MediaManager::new` |
  | `migrate::migrate(&pg, dir)`, `apply_all(&pg)` … | `migrate_pool(&pool, dir)`, `apply_all_pool(&pool)` … |
  | `audit::ensure_table(&pg)`, `fetch_for_entity`, `cleanup_*` | the `_pool` forms |
  | `tenancy::permissions::has_perm(…, &pg)` and friends, their `permissions::` re-exports, `permissions::*_for_model` | the `_pool` forms |
  | `tenancy::authenticate_operator`, `tenancy::ensure_api_keys_table` | `authenticate_operator_pool`, `ensure_api_keys_table_pool` |
  | `audit::upsert_returning_on` | `m.upsert(&pool)` (audited) |
  | `audit::emit_one(&pg, e)` / `emit_many`, `emit_one_my`, `emit_one_sqlite`, `emit_one_pool` / `emit_many_pool` | `audit::emit_one(&pool, e)` / `emit_many(&pool, es)` |
  | `tenancy::permissions::has_perm_on(uid, c, &mut *conn)` | `has_perm_pool(uid, c, &pool)` |
  | `sql::select_rows_on(&pg, &q)` | `select_rows_pool(&pool, &q)` or `QuerySet::fetch_on` |
  | `parent.child_set(&pg)` / `child_set_pool(&pool)` | `parent.child_set(executor)`, any `SqlExecutor` |
  | `qs.explain(&pg)`, `qs.fetch_paginated(&pg)`, `fk.get(&pg)` | `explain_on` / `explain_pool`, `fetch_paginated_on`, `get_pool` / `get_on` |
  | `sql::fetch_with_prefetch`, `sql::annotate_count_children` | `fetch_with_prefetch_pool`, `annotate_count_children_on` |
  | `Fixture::load_into`, `fixtures::load_all` | `load_into_pool`, `load_all_pool` |
  | `NotificationContext::with_database(pg, t)` | the same, with any `Into<Pool>`; it now works on every backend |
  | `migrate::Builder::migrate(&pg, dir)` … | the same methods, taking `&Pool` |

  `sql::insert_on`, `update_on` and `bulk_insert_on` take any `SqlExecutor` instead of a Postgres executor; `bulk_insert_on` returns `Vec<InsertReturningPool>` and takes any `SqlExecutor`; on a raw sqlx executor a bulk insert past the bind cap is refused, so pass a `PoolTx` or the `Pool`. On MySQL `bulk_insert` leaves `Auto` fields unset. An audited `upsert` and an audited `bulk_insert` are refused on MySQL, and so is `insert` on an audited model without a PK. `delete_on` on a raw sqlx executor refuses a delete that cascades into an audited model; run it on a `Pool`, `PoolConn` or `PoolTx`. `insert_tx` / `save_tx` / `delete_tx` now write the audit row of an audited model.
- `PoolConn` is a struct: match `conn.conn()` (a `#[non_exhaustive]` `PooledConn`) instead of the connection. Before: `match &mut conn { PoolConn::Mysql(c) => … }`. After: `match conn.conn() { PooledConn::Mysql(c) => …, _ => … }`.
- Outside code can no longer wrap its own sqlx `Transaction` in a `PoolTx` (`PoolTx::new` is crate-private). Open it with `transaction_pool`, `write_transaction` or `let mut conn = pool.acquire().await?; let tx = conn.begin().await?;`, so the transaction knows its pool.
- Code generic over `DB: Database` that calls `DatabasePools::acquire` or extracts `DatabaseTenant<DB>` now needs the bound `rustango::sql::Pool: From<sqlx::Pool<DB>>`.
- `PoolTx` is a struct: match `tx.conn()` (a `#[non_exhaustive]` `TxConn`) instead of the tx. Before: `match &mut tx { PoolTx::Postgres(t) => … }`. After: `match tx.conn() { TxConn::Postgres(t) => …, _ => … }`.
- Migrate signal receivers read `ctx.pool` and `ctx.tenant`; build contexts with `PreMigrateContext::new` / `PostMigrateContext::new`. Before: `connect_post_migrate_with_target(|ctx, t| … t.pool …)`. After: `connect_post_migrate(|ctx| … ctx.pool …)`.
- `LinkTarget::audience` and `LinkScope::audience` take a `rustango::auth_flows::SingleDb`, so a tenant pool or handler cannot use an unbound scope by mistake: `LinkTarget::audience(&pool, "app")` becomes `LinkTarget::audience(SingleDb::new(&pool), "app")`, and `LinkScope::audience("app")` becomes `LinkScope::audience(SingleDb::new(&pool), "app")`. Multi-tenant apps use `LinkScope::from(&tenant)` and `LinkTarget::from(&tenant)`.
- On Postgres `Model::truncate` no longer cascades or restarts ids: it fails while `RESTRICT` / `NO ACTION` rows point at the table. Call `Model::truncate_cascade` (or `sql::truncate_cascade`) to empty them too. `sql::truncate_sql` is gone; `audit::truncate_with_audit` takes a `TruncateMode`.
- A schema-mode tenant's `search_path` keeps `public` only while an extension lives there (citext installs into it). Then its pool refuses to open while `public` has tenant tables the tenant's schema lacks: run `migrate-tenants`. Without one, `public` leaves the path: registry tables are read through the registry pool. Extensions in a schema that holds tables (such as another tenant's) stay off the path; move them with `ALTER EXTENSION … SET SCHEMA public`.
- A schema-mode tenant whose schema has a database role's name is refused when its pool opens (requests and `migrate-tenants`); `check --deploy` lists it as an error. Rename the role or move the tenant to another schema before upgrading.
- On Postgres, the server (`migrate`, `seed_with`, `serve`) and every tenancy CLI verb refuse to run when a schema named after the database role holds a registry table that also exists later in `search_path`. Drop or rename one copy, or pin `search_path` on the registry URL.
- `testkit::create_tables` also creates the auto-created M2M junctions between the models it is given; a test that built them by hand afterwards can drop that step (`create_junctions` stays and is idempotent).
- Tenant JWTs must carry the org id (`org_id`) as well as the slug: tokens minted before this release are refused, so users sign in again. `TenantSlug` is now `TenantSlug::new(org_id, slug)`, `JwtBackend::issue_for_tenant*` and `UserTokenScope::Tenant` take a `&TenantSlug`, `PageKey::tenant` takes a `&TenantSlug`, and an `OrgResolver` must return orgs with an id for `require_auth` and the JWT routes.
- Tenant session cookies, impersonation handoffs and MCP agent tokens carry the org id: existing ones end once. `TenantSessionPayload::new` / `impersonation`, `tenant_console::decode`, `HandoffPayload::new`, `impersonation_handoff::decode`, `issue_agent_token`, `verify_agent_token`, `verify_raw_agent_credential` and `TestClient::force_login_tenant_user` take a `&TenantSlug`; `hmac_auth::KeyTenantResolver` returns one; both payloads gain `org`.
- Member cookies and SSO flows carry the org id (existing ones end once). `ScopedCache::for_tenant`, `DistributedLock::for_tenant`, `member_auth::mint_cookie` / `decode` and `MemberSessionPayload::new` take a `&TenantSlug` (the first two need `tenancy`; old scoped keys and locks are not read again); `FlowScope::for_tenant` replaces `FlowScope::new` for tenancy orgs; `org` is required in tenant, member and handoff payloads.
- `[security] hsts_max_age_secs` keeps the preset's directives: on `relaxed` it no longer adds `includeSubDomains; preload`, and on `dev` it sends a bare `max-age`. Sites that relied on the added `preload` should use `strict` or set the header.
- A tenant database URL that reaches the registry's own database under another name is refused at create, edit and `migrate-tenant-storage`, and resuming a half-made tenant whose URL now reaches the registry fails; both only warned before. `org_edit::Applied::warning` is gone.
- Migrating a schema-mode tenant into a schema that already holds tables but no rustango ledger is refused; move the tenant to a schema of its own.
- `config::CacheSettings` is `#[non_exhaustive]`: build it from `Default` and set fields.
- Migrations name a new composite FK `<table>_<name>_fkey`, as bootstrap DDL does, not `<name>`; existing ones keep their name and drop as before.
- `Tenant<Postgres>::conn()` is async and takes the connection on first use: write `t.conn().await?` (it returns `Result<&mut PgConnection, TenancyError>`). `Tenant::for_test_pools` takes `&Arc<TenantPools>`.
- `Tenant::for_test` and `contenttypes::render_generic_fk_link` are removed; use `Tenant::for_test_pools` / `for_test_sqlite` / `for_test_mysql`, and build links from `ContentType::by_id`.
- `Cache::touch` has no default: a custom backend implements it without a `get` then `set`.
- Every public `*Error` enum is `#[non_exhaustive]`: add a `_ =>` arm to matches. `AdminError` gains `BadRequest` and `Conflict`; `admin::InlineApplyOutcome` is removed.
- `SslRedirectLayer::exempt` matches whole path segments: `/health` no longer exempts `/healthz`. List each probe path.
- `POST /media/{id}/tags` with a slug that is not stored yet also needs `Add(NewTag)` (`rustango_media_tags.add` under `MediaPerms`).
- On the prod tier `email::from_settings` refuses an unset `[mail].backend`; set it (`console` still works when named).
- `cache::from_settings` panics, and `from_settings_async` errors, on an unknown or mis-cased `[cache].backend` or `file` without `file_cache_dir`, instead of using a per-process cache.
- `DynamicForm` `url` fields take http(s) only and `email` fields must be a deliverable address; both used to accept other values with a warning.
- An admin custom view whose suffix shadows a built-in route (`{id}`, `{id}/edit`, ...) is skipped; rename its suffix.
- `ViewSet::cursor_pagination` on a nullable column panics at build time.
- `#[derive(Model)]` index or `get_latest_by` names that are no column, and unknown `#[rustango::main]` arguments (tokio's included), are compile errors.
- `ModelForm` locks the admin's superuser-only fields by default. A form that should write them, for a superuser or a trusted job, calls `.acting_superuser(true)`.
- `signals::m2m::M2mChangedContext` is `#[non_exhaustive]`: build it with `M2mChangedContext::new(..)`, not a struct literal.
- `TableSnapshot` is `#[non_exhaustive]` and gains `db_table_comment`: build it with `SchemaSnapshot::from_models` or serde, not a struct literal. `SchemaChange` gains `AlterTableComment`. The next `makemigrations` writes a migration for each model that sets a table comment.
- `config::ServerSettings` is `#[non_exhaustive]`: build it from `Default` and set fields, not with a struct literal.
- Operator console cookies, tenant admin cookies and impersonation handoff tokens are signed under a per-kind tag. Every existing operator and tenant session ends once on upgrade; users sign in again.
- `AccessLogLayer` is `#[non_exhaustive]`: build it with `AccessLogLayer::new()` and the setters (or set fields on it), not a struct literal.
- `email::Attachment::content` is queued as base64 text. Workers must run 0.61.3+ (or drain the email queue) before 0.62.0 web nodes enqueue mail.
- `M2MManager::all` and `GenericM2MManager::all` are generic over the key type and `all_as` is gone: write `m.all::<i64>(&pool)` (or annotate `let ids: Vec<i64>`); use `String` / `Uuid` for those keys.
- The deprecated `M2MManager` `_pool` aliases (`all_pool`, `add_pool`, `remove_pool`, `set_pool`, `clear_pool`, `contains_pool`) are removed; drop the suffix.
- `reverse_has` / `generic_has` with a `self_pk_column` that names no column of the model no longer compiles (it used to fall back to the primary key).
- `sql::bulk_insert_on` and the derive's `bulk_insert_on` take any `SqlExecutor`: a `&Pool`, a held `PoolConn`, a `PoolTx`, or a Postgres sqlx executor. Past the bind cap they write in chunks inside one transaction; a raw sqlx executor cannot, so it refuses there.
- UpdateView's `object` holds only its field list and the primary key, and the bulk-delete confirm `objects` only the ListView `.fields()` and the key. A template that reads another column lists it with `UpdateView::context_fields`.
- ViewSets now enforce every `register_object_permission!` hook and `register_queryset_scope!` scope on their table; `admin_add_hooks()` is removed. An API that guards rows itself calls `.skip_object_permissions()`.
- Rename `register_admin_object_permission!` to `register_object_permission!` and `register_admin_queryset!` to `register_queryset_scope!`; the old names warn until 0.65.0. `ObjectPermission` gains `origin`: build it with the macro.
- A hook that read `admin::session::is_superuser` should call `object_permissions::is_superuser`, which also accepts API superusers and never an agent or a credential for another tenant.
- `ViewSet::for_model` panics on `rustango_api_keys` and `rustango_agents`.
- A ViewSet page or offset list under a `view` hook is a 400 past `view_hook_scan_cap` rows; add a queryset scope or use cursor pagination for big tables.
- `ViewSet::view_hook_scan_cap` defaults to 2 000 (was 10 000): set it back for bigger hooked lists. A serializer `nested`/`many`/`slug` field onto a table with a `view` hook or queryset scope now panics at mount; drop the field or call `skip_object_permissions()`.
- Admin bulk actions skip selected rows the `view` hook hides, as they skip rows outside the queryset scopes.
- The admin answers 404 instead of 403 on the item pages of a row its `view` hook hides.
- A tenant ViewSet refuses (403) a principal bound to another tenant, and its hooks see a principal with no tenant as anonymous: set `TenantSlug` next to your own `AuthenticatedUser` / `Principal`, or use `require_auth`.
- A ViewSet create or update whose row would leave a `register_queryset_scope!` scope is a 403; `ViewSet::for_model` also panics on the tables the admin never serves (TOTP secrets, passkeys, database servers).
- `TestClient` panics when a response body fails to read or passes 16 MiB; it used to return an empty body.

- A tenant needs a host, a path prefix or a port: `create-tenant`, the console and the webhook refuse one with none (a configured apex domain still gives the `<slug>.<apex>` default), and `edit-tenant` refuses clearing the last. `FirstAdminHandover::hand_over` returns `Result`.
- `JobQueue::dispatch` refuses a job type with no handler registered on that queue (`JobError::Queue`). A producer whose jobs a worker in another process runs registers them too, or builds its `PgJobQueue` with `.allow_unregistered_dispatch()`.
- A `RUSTANGO_SESSION_SECRET` that is not a valid base64 key no longer signs MCP agent tokens: they use the saved session key off prod and a per-process key on prod, so tokens issued under a passphrase stop verifying. Set a key from `openssl rand -base64 32`.
- `apply_all` / `apply_all_pool` fail when a declared or `unique_together` index cannot be created, instead of skipping it with a warning.
- The tenant admin's sidebar and `<title>` now show `[admin] title` (else `[brand] name`) before the tenant's display name when the org has no `brand_name`; set `brand_name` on the org to keep a per-tenant name.
- Template views without `.fields()` now hide `#[rustango(secret)]` fields, sealed casts and columns named `secret`, `token`, `api_key`, `private_key` or ending in `_password`, `_secret`, `_token`, `_api_key`, `_private_key`, and the admin always masks them. List a field in the view to show it there; `#[rustango(secret = false)]` opts a non-sealed name out everywhere.
- `FieldSchema` and the derive's `FieldSchemaParts` gain `secret: Option<bool>`; neither has `Default`. Build a `FieldSchema` with `FieldSchema::new` (it is `#[non_exhaustive]`), and set `secret: None` in a hand-written `FieldSchemaParts`.
- `ListView`, `DetailView`, `CreateView`, `UpdateView` and `DeleteView` `for_model` panic on `rustango_api_keys`, `rustango_agents`, the SSO tables and the TOTP, passkey, database-server and tenant-database tables; serve those through the admin or their own flows.
- `ViewSet` and the template views also refuse `rustango_operators`, `rustango_admin_users` and `rustango_agent_grants`; the admin still serves them.
- These column names now also count as secret (alone or after `_`): `passwd`, `passphrase`, `pwd`, `jwt`, `apikey`, `privatekey`, `encryption_key`, `signing_key`, `secret_key`, `access_key`, `credential`, `credentials`, plus `*_password_hash` and `*_database_url`. Add `#[rustango(secret = false)]` to keep one visible. A custom access-log `redact` list can no longer drop any credential word (`password`, `token`, `secret`, `api_key`, ... and these), even inside a joined key such as `secretary`.
- Settings keys that did nothing are removed, and a file or `RUSTANGO__*` var that still sets one fails to load with what to use instead: `[sso]` (add a provider in the admin), `[admin] primary_color` (`[brand] primary_color`), `[admin] csrf_cookie_secure` (`[security] secure_cookies`), `[admin] session_timeout_minutes`, `[auth.jwt] issuer` / `audience`. `config::SsoSettings` is gone. `manage audit-cleanup` with neither `--days` nor `--keep-last` now prunes to `[audit] retention_days`.
- Admin bulk actions run only in the admin's transaction: `register_action`, `register_action_with_perm`, `AdminActionFn` and their `TenantAdminBuilder` / `server::Builder::admin_register_action*` twins are removed. Use `register_tx_action*` (`admin_register_tx_action*` on `server::Builder`) and write through the transaction:

  ```rust
  // before
  .register_action("posts", "publish", |pool, pks| Box::pin(async move {
      Post::objects().filter("id__in", SqlValue::List(pks.to_vec()))
          .update().set("status", "published").execute_pool(pool).await?;
      Ok(())
  }))
  // after
  .register_tx_action("posts", "publish", |tx, pks| Box::pin(async move {
      let q = Post::objects().filter("id__in", SqlValue::List(pks.to_vec()))
          .update().set("status", "published").compile()
          .map_err(|e| AdminError::Internal(e.to_string()))?;
      rustango::sql::update_tx(tx, &q).await?;
      Ok(())
  }))
  ```

---

## 0.61.16

- `HeaderResolver` and `PortResolver` now cache for 30 s like the host resolvers. A tenant created, suspended or re-slugged by another process is seen within the fingerprint poll (`RUSTANGO_HOST_GEN_CHECK_SECS`, 5 s by default); writes through rustango in the same process are seen at once.

---

## 0.61.15

### SSO

- Run `makemigrations` and `migrate`: the SSO provider and link tables get new columns, and three tables are new. Until then sign-in keeps working with no rules (a warning is logged), but a new email link cannot be saved.
- `SsoProvider`, `SharedSsoProvider` and `SsoLink` struct literals must set the new fields; the defaults are `None`, `false`, `{}`, `username_from: "email_local"`, `username_clash: "suffix"`.
- A provider field that does not parse (written past the admin) refuses every sign-in through it until fixed.
- An email link to an existing account still needs an IdP-verified email; a Microsoft email now counts as verified when the id_token says `xms_edov` or the provider pins its `tid`.
- `LinkRefusal` has a new `Policy` variant.
- Every refused SSO sign-in now looks the same to the browser: the member flow shows one "You can't sign in with this account" page (403) instead of separate not-linked / no-account / inactive / unverified pages, and the tenant and admin logins redirect with `sso_error=nouser` (no more `sso_error=inactive`). The reason is in the server log and the audit log.
- A provider table with only some of the policy columns refuses SSO sign-in until `migrate` runs.
- Sign-up follows a provider's `signup_mode`. Left empty, nothing changes: the tenant login never signs up, and the member flow follows `auto_provision`. A set `signup_mode` overrides `auto_provision` on the member flow.
- A provider whose sign-up fields do not parse (`signup_mode`, `role_map`, ...) refuses every sign-in through it.
- `ResolvedProvider` has new `policy`, `signup` and `lifecycle` fields; `TenantAccounts` is now public.
- `role_map` reads its claims only from a verified id_token when the provider has a JWKS; a userinfo-only provider keeps reading userinfo. A sign-in with none of the role claims leaves the mapped roles alone.
- `ViewSet::for_model` panics on an SSO table (`rustango_sso_*`, `rustango_shared_sso_providers`); manage those rows through the admin.
- `StaleLinks` now defaults to `Drop`; call `set_stale_links(StaleLinks::Warn)` at startup to keep the old behaviour (do so if account `created_at` values were imported or backfilled after their links).
- A link is stale only when made more than an hour (was 5 minutes) before its account; each dropped link is logged at error level with the user id and provider source.
- Deleting a user in the admin (single or bulk) deletes its SSO links in the same transaction; a soft delete keeps them.
- OIDC discovery fails when the document has no `issuer` or it differs from the configured one (a trailing `/` is ignored). Set `issuer_url` to the IdP's exact issuer.
- The admin refuses an SSO link whose `provider_source` its database does not hold: `admin` and `shared` are valid only in the bare admin's and a tenant's database respectively.
- `sso_only`, `password_login`, session lifetimes and `auto_deactivate_after_days` are now enforced. An `sso_only` user's password is refused on every login and by `confirm_password_reset_pool` (new `AuthFlowError::PasswordLoginDisabled`); `authenticate_user_pool` returns `None` for them. Without the registry, a user linked through a shared provider is refused a password there.
- A shared provider grants no roles in a tenant until the tenant's `SsoSharedOverride.allowed_roles` names them.
- `sync_roles_on_login = false` now also skips the role map on a first email link or re-link.
- SSO sign-up is limited to 100 per tenant per hour unless `signups_per_hour` says otherwise (`0`: no limit).
- `LoginScope` has a new `Sso` variant.
- Schedule `sso-deactivate-idle` (tenancy manage) if a provider sets `auto_deactivate_after_days`.
- A failed password lockout does not stop SSO sign-in; to stop a user, set `active = false`, which SSO refuses.
- `tenancy::authenticate_user` is deprecated: it skips the SSO password rules. Move to `authenticate_user_pool` on the tenant's pool.
- A provider's `sso_only` binds its users while the provider is disabled too, and a link to a deleted provider counts as `sso_only` until an admin removes the link. Unreadable tenant SSO settings let only superusers use a password.
- The bare-admin password login honours `sso_only` on its providers. `sso_only` does not stop API keys or MCP agent secrets.
- Tenant logout now lands on `login?local=1`. `sso-deactivate-idle` only switches off users who cannot use a password there.
- `LinkTarget::with_registry` lets a reset read shared providers' rules; without it a user linked through one is refused a reset.
- The domain allowlist never passes an unverified email.
- A user linked to SSO by email (or re-linked) has their password locked, sessions ended, API keys deleted and own agent keys switched off; to use a password again they reset it, and new keys must be made.
- Any role (even one without permissions) makes a tenant user privileged: email linking needs `allow_email_link_staff` for them.
- `OAuth2Flow` has new `nonce` and `next` fields (struct literals must set them). An OIDC IdP must echo the `nonce` in its id_token.
- The member SSO callback ignores `?next`; pass it to the begin URL instead (`{login}/sso/{slug}?next=/path`).
- SSO flow cookies are named `__Host-…` on HTTPS at `/`, and only that name is read there: a sign-in started before the deploy fails once with `expired` and must be restarted.
- Under a path prefix, the member `?next` must stay under the prefix; otherwise the default landing is used.
- Domain invites for public suffixes or free mail domains are refused, and a new domain invite needs `max_uses` or `expires_at`.
- Tenant SSO provider rows with a bad slug, unknown kind or a plain `http://` issuer (outside dev) can no longer be saved in the admin.
- The bare admin refuses SSO from a Host that `security.allowed_hosts` (or `Builder::allowed_hosts`) does not list.
- A multi-tenant Microsoft provider (`kind = microsoft`, or `oidc` on `/common` or `/organizations`) ignores `role_map` and `required_claims` claims until `allowed_idp_tenants` is set: no roles sync and required claims refuse.
- `SsoSharedOverride` has new fields (`shared_provider_id`, `shared_issuer`, `allow_email_link`, `allow_email_link_staff`); `shared_slug` is no longer unique. An override binds to its shared row on first use; after the operator repoints that row at another issuer, delete and re-add the override. `SharedOverride::load` takes the provider key.
- `deactivate_idle` returns `IdleSweep` (deactivated ids and a failure count) and stops when the tenant settings cannot be read.
- `find_or_provision_member` is deprecated: it ignores the provider's policy.

## 0.61.14

### Forms and ViewSets

- A JSON `""` on a nullable `String` field is now stored as `""`, not NULL (ViewSet bodies, `ModelFormFor::from_json`). Send `null` to clear a field. What this changes:
  - a nullable field with `choices` refuses `""` with a 400 where it used to store NULL;
  - a nullable UNIQUE field stores `""` once; a second `""` is a 409 where it used to add another NULL.
- `derive(Form)` `bool` fields accept only `true`, `1`, `on`, `yes`, `false`, `0`, `off`, `no` (any case) or empty. Anything else, such as a custom checkbox `value="checked"` or `value="newsletter"`, `t`, `y` or `2`, is now the field error "Enter true or false."; it used to read as `true`.
- NaN and infinity on float fields are a field error in ModelForm, admin and ViewSet writes.
- A Decimal form value may use scientific notation (`1e3`).
- `validate_decimal` with both bounds refuses values a `NUMERIC(p,s)` column cannot hold and accepts trailing fraction zeros. It checks `max_decimal_places`, then `max_digits`, then the new `max_whole_digits`, so a value that broke `max_digits` keeps that code.
- The admin edit form keeps a stored `""` in a nullable text field left empty; it can no longer turn that `""` into NULL. Clearing a non-empty value still stores NULL.
- Pagination links keep every value of a repeated query key; they used to keep only the last.
- The workspace `serde_json` now enables `raw_value`. Through feature unification your app's `serde_json` gets it too; the feature only adds API.

### Admin

- Admin writes now refuse an FK to a target row the user's hooks hide; a form that relied on it gets "no such object".
- Admin audit entries for edits and deletes are filed under the canonical key (`7`, not `007`); older entries keep the spelling they were filed under.
- A blocked admin delete answers `Accept: text/html` with an HTML 409 page instead of JSON.
- When two inlines on one parent show the same child table, their formset prefix is `<child>-<fk column>` (generic: `<child>-<ct column>-<pk column>`), not `<child>`; code that posts these forms by hand must use it.
- Inline `readonly_fields`, the child's `readonly_fields` and superuser-only fields render as text in inline rows, not inputs.
- A blank inline add-row value for a field with a column default now stores the default instead of failing with "required".
- A list facet in show-all mode keeps the active value past the cap and shows the rest as "+N more" text.
- The bare admin login page links a favicon (the brand favicon when set).

### Server and tenancy

- `resolve_user_agent_grants_pool` and `create_user_key_pool` treat an inactive key owner as entitled to nothing; an inactive superuser no longer resolves to every skill.
- `WsHub::upgrade(ws)` → `upgrade(ws, shutdown)` and `ws_handler(socket, hub)` → `ws_handler(socket, hub, shutdown)`. Add a `shutdown: rustango::shutdown::Shutdown` extractor to the handler and pass it on.
- `RegisteredHostResolver` is no longer a unit struct: build it with `RegisteredHostResolver::new(apex)`.
- `org_host::add_host(registry, slug, host)` → `add_host(registry, slug, host, apex)`; a host equal to the apex is refused with the new `HostError::IsApex`. `HostError` is now `#[non_exhaustive]`: a `match` on it needs a `_` arm.
- `server::Builder::from_env` fails when the database env is missing or invalid; set `DATABASE_URL` (it no longer falls back to a built-in URL).
- A tenant whose stored path prefix is now a console route can be edited again while the prefix stays the same; a new one is still refused.
- `TenantProvisioner` has a new `resume` method with a default that refuses; implement it to let the console resume tenants.
- The console's new-tenant "Test connection" needs a slug or an explicit URL, and refuses what Create refuses (taken slug, bad fields).
- `/ready` skips its `SELECT 1` and reports the database ok while every pool connection is checked out, but only within 30 seconds of its last passed ping; after that it pings, and a hung database is 503.
- At the bucket cap, `RateLimitLayer` also drops partly spent buckets (fullest first) down to 7/8 of the cap, even when the sweep freed room.
- Activating a tenant left inactive by a failed create run (console edit, `edit-tenant --activate`, `org_edit::apply`) now fails with a validation error; resume the run instead.
- Console impersonation of a missing or inactive tenant redirects with an error message (303) instead of a 404 or 409 text page.
- `cargo rustango new --rustango-path` resolves a relative path from where you run it, not from the new project, and fails when the folder has no `Cargo.toml`. The new project's `Cargo.toml` gets the absolute path; make it relative before you commit it.
- `manage db:info` prints a `sqlite feature:` line and no longer the old MySQL notes; without the `cache` feature, `clear-cache` and `createcachetable` are hidden from `--help` and say which feature they need.

### Migrations

- Tenancy `downgrade` (registry, `--tenant`, `--all-tenants`) now rolls back `<app>/migrations/` files too, newest first in apply order: `downgrade [N]` may pick an app-folder file where it used to pick one from `migrations/`.
- `downgrade [N]` (tenancy and plain `manage`) undoes the most recently applied files by the ledger's `applied_at`, not the last names on disk. `downgrade <target>` rolls back only files of the target's folder applied after it; later files in other folders stay applied and are listed.
- Tenancy `migrate <target>` and `downgrade <target>` refuse a name found in two migrations folders; rename one.

### Sign-in

- `AuthSettings` has a new field, `login_field`; build it with `..Default::default()`.
- The tenant sign-in and password pages show `tenant_name`, now the display name or else the slug. A custom `tenant_login.html` gets `login_label`, `login_input_type` and `login_autocomplete`; the form field is still named `username`.
- With `login_field = "email"`, a user without an email, or sharing one with another user ignoring case, cannot sign in; the server logs each tenant that has such users at boot. `/auth/login` also accepts `{"email": …}`.
- The `user_logged_in` signal from the tenant sign-in form carries the stored username, not the typed one.
- `tenancy::authenticate_user_pool` matches by `login_field` too; the Postgres-connection `authenticate_user` still matches the username only.

### ORM

- `derive(Model)` no longer compiles with an unknown name in `validators = "..."` (it failed every write at runtime) or with `validators` on a non-`String` field (it never ran). Fix the name, or drop the attribute from the field.
- `Model::where_not_in` past the bind cap (SQLite 32766, MySQL 65535) now fails with `ExecError::InListUnsplittable` before reaching the database. Postgres binds one array and is unchanged.
- A `DatabaseCache` table name with a dot is now `schema.table`; a table whose own name holds a dot no longer works.
- Media `set_tags` takes a row lock on the media row (one more query per call).
- `contenttypes::for_each_row_of_ct` now skips rows hidden by the model's global scopes.
- `get_or_create` / `update_or_create`: when `create_fn` fails with a unique violation, the query runs again and the row found is returned with `created = false`; other errors still return as before.
- `find_many_or_fail` runs one existence query per requested key that matches no returned pk exactly.
- `testkit::migrate_framework` / `create_framework_tables` now build a framework table from your own model when you declare one on it (as migrations do); a test that expected the stock columns there sees your model's.

### Storage and webhooks

- `cache_query(true)`: a QUERY body over 1 MiB now reaches the handler uncached (it was a 413); add a body-limit layer to keep rejecting it.
- `LocalStorage::url` and `cdn_url` percent-encode the key; a caller that encoded the key first now gets it encoded twice.
- `LocalStorage::exists` is false for a directory, and `load` of one is `NotFound`.
- `WebhookSubscription::header` replaces a default header of the same name (any case) and ignores `X-Webhook-Id`, `-Event` and `-Signature`.
- A webhook `Retry-After` is honoured only up to two minutes after dispatch (it was up to an hour).
- `WebhookSubscription::header` with `Host`, `Content-Length`, `Transfer-Encoding`, `Connection`, `Upgrade`, `TE`, `Trailer`, `Keep-Alive` or `Proxy-Connection` (any case) makes `dispatch` fail; a queued row with one dead-letters.

### i18n and time

- A plural lookup served from a fallback locale now uses that locale's rule (Russian 21 from an English entry reads "21 pages", not "21 page"). An `ngettext` with no catalog entry picks the source string by the default locale's rule.
- Under `with_offset`, `naturalday`, `dateformat` and `timeformat` render in that offset; `O`, `T`, `e` and `Z` show it. Without an override they stay UTC. `dateformat::format_datetime` is generic over the timezone.
- A datetime with no zone (a `NaiveDateTime` column, `"2026-06-05T00:00:00"`) is read as UTC and then shifted, so under `-08:00` it shows the evening before.
- `i18n::timezone::activate` is deprecated (it was always a no-op); use `with_offset`.

### Settings

- `[database] url` and `RUSTANGO__DATABASE__URL` now connect when no env var names a database. Order: `DATABASE_URL` (or the `DB_*` vars), then `RUSTANGO__DATABASE__URL`, then `[database] url`. The env still wins, so a URL committed in a settings tier is used only where `DATABASE_URL` is unset. Boot logs which source the URL came from (never the URL).
- On the prod tier a database URL from a settings file is refused, from any file: the app does not start and `check --deploy` reports an error. Set `DATABASE_URL` or `RUSTANGO__DATABASE__URL` there.
- Boot (`Cli::run` after `with_settings`) now warns once per key that nothing reads (every `[sso]` key, `[auth.jwt] issuer`/`audience`, three `[admin]` keys), naming what to use instead.
- New `check --settings` lists every key and where its value comes from, secrets hidden. It reads `config/` for the `RUSTANGO_ENV` tier, which can differ from settings the app built itself.
- On the staging tier without a usable `RUSTANGO_SESSION_SECRET`, the tenancy server warns at boot that its `./var/` session keys are per pod.

---

## 0.61.13

### Tenancy

- A path-prefix tenant's login only redirects inside its own prefix: a `next` of `/`, another tenant's prefix, or a path with `..` segments goes to the tenant root (`/t1/`) instead. This also applies to a tenant with both a host and a prefix when it is reached under its prefix.
- `create-tenant --path-prefix` without `--host-pattern` (and the console form, `manage::api::create_tenant` and `Provisioner::provision`) no longer fills in `<slug>.<apex>`; such a tenant is reached at `<apex>/<prefix>/`. A tenant created that way earlier keeps that host and its links still use it: clear it with `edit-tenant <slug> --host-pattern ''`.
- A path prefix equal to an operator console segment (`/orgs`, `/login`, `/audit`, `/__static__`, …) or `/health` / `/ready` is refused. Such a tenant was already unreachable on the apex; give it another prefix before its next console edit.
- `manage migrate` (and `migrate-registry` / `migrate-tenants`) now applies `<app>/migrations/` folders; run it once after upgrading to catch up what only boot applied before.
- `check` may now warn about pending `system/` steps; `manage migrate` applies them.
- `migrate-tenant-storage` away from a database made with `--server` deletes its `rustango_tenant_databases` row; drop the old database and login by hand.
- Boot, provisioning and `manage migrate` apply the project's one `system/migrations/` chain once per database, then each app folder's own files. App folders no longer get a `<app>/system/` dir: delete any that earlier runs wrote, and don't commit them.
- `migrate_registry`, `migrate_tenants*` and `migrate_one_tenant` given a `migrations` dir or a project root now apply its `<app>/migrations/` folders too.
- The tenancy CLI picks the registry backend from the `DATABASE_URL` scheme on every build. `mariadb://` is refused; write `mysql://`.
- A path-prefix tenant links its logo and favicon at `<prefix>/_brand/<slug>/<file>`, not `/_brand/…`. Host tenants and direct storage (S3/CDN) URLs are unchanged.

---

## 0.61.12

### Tenancy

- `rustango_orgs.path_prefix` gets an index. In a tenancy project run `cargo run -- makemigrations` to write the system migration, commit `system/migrations/`, then `migrate`.
- Tenancy `check` reports tenants behind on tenant-scoped migrations and reads every active tenant's ledger to do so (eight at once, 5 s each); an unreachable tenant is a warning. `check --no-tenants` skips them.
- That report includes the framework's tenant-scoped system migrations, listed as `system/<name>`.
- Off the prod tier, `run-server` now uses the same key files as `server::Builder`: `./var/.rustango_tenant_session.key` and `./var/.rustango_operator_session.key` instead of `./var/.rustango_session.key`. Dev sessions signed by `run-server` end once; with `RUSTANGO_SESSION_SECRET` set nothing changes.

### Tenancy CLI

- Off the prod tier, `create-tenant --admin-email` and `set-password-link` create `./var/.rustango_tenant_session.key` when it is missing, as the server does on first boot. `create-api-key` still only loads it.
- Flags a verb used to ignore are now errors: `--schema-name` with database mode (`create-tenant`, `migrate-tenant-storage --to database`), `--database-url` with `migrate-tenant-storage --to schema`, `edit-tenant --database-url` on a schema-mode tenant, and any argument to `list-tenants`.
- The operator console's tenant edit form also refuses a database URL on a schema-mode tenant.

### Signals name the tenant (breaking)

`UserLoggedInContext`, `UserLoggedOutContext`, `UserLoginFailedContext`, `AdminSaveContext` and `AdminDeleteContext` have a new `tenant: Option<String>` (the tenant's slug; `None` outside a tenant) and are now `#[non_exhaustive]`. Code that builds one with a struct literal uses `::new(...)`, then `.with_tenant(...)` if needed. An exhaustive pattern on one, such as `let AdminSaveContext { table, pk, change } = ctx`, breaks too: add `..`.

### Sealed casts and reseal

`FieldSchema` has a new `cast: Option<FieldCast>` field; the derive fills it, and `FieldSchema::new` sets `None`. `reseal-tenant-secrets` now also re-seals every model's `Cast<EncryptedString>` columns, on the registry and in each tenant, and reports them as `cast <owner>/<table>.<column> <pk>`. It opens tenants for this only when a tenant model has such a column, one tenant at a time, and reads each column in pages of 500 rows by primary key.

- A hand-written `FieldSchema { .. }` literal inside the crate, or a `FieldSchemaParts` literal, must add `cast`; outside the crate use `FieldSchema::new`. `FieldCast` (`Sealed`, `Other`; `#[non_exhaustive]`) is a new public type in `rustango::core`. `CastValue::KIND` is doc-hidden: leave it at its default in your own casts.
- The derive sees a cast only as `Cast<C>` or `Option<Cast<C>>` written out; a type alias for a cast is refused at compile time.
- A model with a sealed cast but no single-column primary key is reported as `cast <table>: no primary key` (or `composite primary key`) and fails the run. A value neither key opens, or a non-text cell, is reported as `left alone` and does not fail the run; the summary counts them.
- A schema-mode tenant that still stores a database URL is reported as `<slug>: schema mode reads no URL, left alone`. The summary now reads `N left alone` without `(cannot be opened)`.

### Admin inline history

An inline add, edit or delete of a child without `audit(...)` now writes an audit row, after the commit and best-effort, as the child's own page does. `admin::InlineApplyOutcome` is deprecated: no API returns it.

### SSO link index

`SsoLink` has a new index on `(provider_source, provider_id, subject)`. Run `makemigrations`, then `migrate`, to add it to `rustango_sso_links`.

### Cache counters and NUL values

`Cache::incr` counts a stored value only in the exact form `incr` writes. `"007"` and `"+7"` were read as 7 by the memory, file, PG and MySQL backends and now count as 0, as on SQLite. `RedisCache::incr` on a non-integer value now restarts the counter at `by` instead of returning an error. A value with a trailing line break (`"5\n"`) also counts as 0; MySQL read it as 5. `set`, `add` and `set_forever` with a NUL character now fail with `CacheError::Serialization` on every backend; use `set_bytes`.


## 0.61.11

### Migrations and data

- Tenancy `downgrade` runs over the registry-scoped files only and prints `registry: …`; add `--tenant <slug>` or `--all-tenants` to roll back tenant-scoped migrations. `--all-tenants` only prints each tenant's plan until you add `--yes`; `downgrade <target>` rolls back what was applied after `<target>`.
- `loaddata` inserts a nullable FK as NULL and sets it after every row only when the fixture's rows form a table cycle; a row in a cycle may then briefly hold NULL. `"pk": null` now means "no pk". On MySQL a cycle row whose key the database generates (not AUTO_INCREMENT) is refused until it has a `pk`.
- Idempotent DDL no longer treats a SQLite "duplicate column name" in `CREATE TABLE`, or a PG `CREATE TABLE` that clashes with a type name (42710), as "already exists".
- `is_pg_dup_object_error` now also treats a racing `CREATE EXTENSION` (`pg_extension_name_index`) as "already exists".

### Roles

- `get_or_create_role` (PG) and `get_or_create_role_pool` now insert-or-ignore, then read. A role that is still missing after that is a `TenancyError::Validation`, not id `0`. A new role is no longer written through `save_pool`, so model save hooks and signals do not fire for it.

### One password policy

The CLI password verbs (`create-user`, `create-operator`, `create-admin`, `reset-password`, `change-password` and the rest), the change-password pages and the set-password links now share one rule: at least 12 characters, a digit or a symbol, and not a well-known weak password. Scripts that set weaker passwords add `--skip-validation`. `BUILTIN_FORM_MIN_LENGTH` is now 12 and sets the length rule in `passwords::strength_score`. `check_builtin_form_password` needs the `passwords` feature, and its error code is now `password_too_weak` instead of `password_too_short`. The password fields' `minlength` is 12. The admin forms for tenant users, operators and admin users apply the same policy to a new password and show its error on the form.

### Change password keeps this session

A tenant or operator password change now ends only the other sessions; the response re-issues the current cookie.

### CSRF and MCP

- With the `mcp` feature, `Cli::with_csrf()` / `with_csrf_config()` skip CSRF on the MCP endpoints only: `{prefix}`, `{prefix}/token`, `{prefix}/oauth/token` (`[mcp] prefix`, default `/mcp`). MCP clients send no CSRF cookie; the single-database `mcp::router(pool)` checks no token, so guard it yourself. A `/` prefix exempts nothing. The paths are exempt whether or not an MCP router is mounted; keep cookie-auth routes off them. Boot logs a warning naming them.
- `CsrfConfig` has a new public field, `exempt_paths` (exact paths); a struct literal without `..Default::default()` must add it.

### Scaffolder

- `cargo rustango new --template api|fullstack --features tenancy` is refused; use `--template tenant` (or `--features tenancy` alone).
- `startapp` (plain and tenancy) now ends with `next: cargo run -- makemigrations && cargo run -- migrate`. It no longer prints the `mod <app>;` step it already did, the `init-tenancy` step or the `--with-bootstrap-migration` advice; with no `lib.rs`/`main.rs` the `pub mod` line is a `! manual:` step.
- `make:viewset --tenant` output authenticates with HTTP Basic (`ModelBackend`) only; a signed-in browser session gets 401. Add `ApiKeyBackend` or a `JwtBackend` for token clients.

---

## 0.61.10

### ORM set operations and writes

- On PG and MySQL, `a.union(b).intersection(c)` now returns `(a ∪ b) ∩ c`, not `a ∪ (b ∩ c)`; write `a.union(b.intersection(c))` for the old rows.
- `bulk_upsert_pool` drops earlier rows that repeat a key in the batch; `dates()` / `datetimes()` leave out NULLs.
- M2M `add` fires `Add` only when a row went in, so another unique key on the through table that skips the insert fires nothing. On a through model with no unique `(src, dst)` key it checks for the link first, in a transaction; two concurrent adds of one link can still both insert on PG and MySQL.
- A `union`, `intersection`, `difference` or `distinct()` branch ordered by a column outside a `values_*` projection now fails with `SqlError::SetOpOrderOutsideProjection`; select the column, or use `union_all`.

### Model attributes, check and MCP

`default = "…"` is raw SQL: a bare word such as `"draft"` and a non-number on a numeric field (`"abc"`, `"true"`, `""`) now fail to compile; write `"'draft'"`. `primary_key = false` and the like are refused as no-ops. `makemigrations` now refuses an `fk` / `o2o` that names a model instead of its table, or a column its registered table lacks; a table no model registers only logs a warning. `manage check` warns on unmade or unapplied migrations; in tenancy it counts registry migrations only. MCP tool results that are not objects lose `structuredContent` and keep the text block. The translations editor reloads only translators passed to `i18n::db::register_live_translator`.

### Single-database admin and boot migrate

Bare-admin audit rows now carry `user:<id>` instead of `system`. Single-database `migrate` and `runserver` now fire `pre_migrate` / `post_migrate` with `tenant = None`; a receiver that assumed a tenant run must check. `runserver` gives up after 300 s waiting for another run's migrate lock; raise `[server] migrate_lock_timeout_secs`, or set `[server] migrate_on_boot = false` and run `migrate` as a deploy step. `ServerSettings` has two new fields, so a struct literal needs `..Default::default()`. `set-admin-active`, `reset-admin-totp` and `reset-operator-totp` are now built-in verbs, so a command registered under one of those names is refused. The bare change-password form refuses the current password as the new one.

### REST API and template views

- `ViewSet::for_model`, `filter_fields`, `search_fields`, `ordering_fields`, `ordering` and `related_filter` panic on a name the model lacks; `#[derive(ViewSet)]` hits it at `router()`. Fix the typo the message names.
- Cursor pagination with a `#[derive(Serializer)]` that does not render the cursor field or the primary key panics at mount, where it used to 500 per request.
- `require_auth` / `require_perm` bodies are JSON (`{"error","message","status"}`) instead of plain text, and a database error during the credential lookup is a `503`, not a `401`.
- `FormView` answers invalid input with `422` (was `200`); a bool checkbox and a `blank` string field have `required: false` in `form.fields`, as does a defaulted field on a create form.
- DetailView and TemplateView now set the CSRF cookie on a first GET, so a CDN that skips responses with `Set-Cookie` no longer caches those pages.
- `CorsLayer::permissive()` now exposes `Retry-After`, `Idempotent-Replayed`, `ETag`, `Location` and `Link`.
- `SecuritySettings` has three new fields (`cors_allowed_headers`, `cors_expose_headers`, `cors_allow_credentials`), so a struct literal needs `..Default::default()`.
- A ViewSet and `permission_required(_or_403)` return `503` when the permission read fails (was `403`).

### Admin, auth and run-server

- The bare admin's `static_url` is now under its mount: the favicon is `<admin_prefix>/__static__/icon.png`. Sessions are no longer waived for `/__static__` paths.
- Basic-auth (admin and tenancy) and API-key credentials take one slot on a shared counter before the compare: the account lock for a known client, else the per-IP limit (the global one without a client IP). A right credential gives it back but never clears the account's failures; only a login does. That costs about six cache calls per request (four reads, an `incr`, a `decr`). A wrong one keeps it. When the lockout cache errors, the attempt is admitted uncounted (logged as a warning) but still takes a per-IP and global slot, so an outage disables the account lock rather than every login. Unknown clients reserve a full login slot, as before. Parallel right requests from one Basic account past `max_attempts` wait for a slot, at most one `hash_wait`.
- `require_perm` returns `503` when the permission read fails (was `403`).
- Resetting a TOTP device (operator console, `reset-operator-totp`, `reset-admin-totp`) now signs that account out everywhere, even when it has no device.
- `[security] cors_allow_credentials = true` with `cors_allowed_origins = ["*"]` is now off, with a logged error; it never worked in browsers. With credentials, a `"*"` in `cors_allowed_headers` / `cors_expose_headers` is dropped: list the headers.
- `default = "current_user"`, `"session_user"` and `"user"` still fail to compile, now with a message that names Postgres as the only backend that takes them.
- `check --deploy` on a single-database Cli no longer warns about `RUSTANGO_APEX_DOMAIN`.

### Migrations, links, i18n, admin and REST

- `migrate <target>` forward now applies pending framework system migrations and the bootstrap tables first, as plain `migrate` does, and fires `pre_migrate` / `post_migrate`. Its output is the plain `migrate` one (`applied …` / `nothing to migrate`), not `touched …` / `already at …`; a backward target keeps the old lines. An unknown target now fails before anything runs.
- `forget-pending` refuses a migration another file builds on; forget the newest first.
- Data-op SQL runs unprepared, so it can hold several statements on every backend.
- `signed_url::sign` / `verify` ignore a `#fragment` and `sign` keeps it after the query; a link signed over a fragment before this no longer verifies.
- A catalog key over 200 chars is no longer stored in `rustango_translations`; it keeps its file value.
- Admin list facets for a field named like a list param (`page`, `year`, ...) link `?<field>__exact=`; `?<field>__exact=` works for any field.
- A `BodyLimitLayer` now sets a ViewSet's create/update cap, so one below 4 MiB lowers it and one above raises it.
- `manage startapp` and `make:*` read Cargo.toml: a dependency renamed from `rustango` gets its name in the generated code.

### `rgo` short name

`#[derive(Model)]` now also claims the `#[rgo(...)]` attribute; a model that put another macro's `#[rgo]` on itself must drop or rename it. `rgo` on crates.io is a different crate, so use it as a rename: `rgo = { package = "rustango", … }`. `cargo install cargo-rustango` now installs a second binary, `cargo-rgo`.

### ORM shortcuts

- `latest(field)` / `earliest(field)` (and the `_default` forms) skip rows where `field` is NULL; they return `None` when every row is NULL.
- `last()` on a queryset with `limit` / `offset` reads the slice and returns its last row.
- `update().set()` on one field twice sends only the last assignment; on MySQL a later `set_expr` now reads the old value, not the earlier `set`.
- `find_many`, `where_in` and `destroy` past the bind cap run one statement per batch; `destroy` runs its batches in one transaction.

### Migrations, secrets and auth

- `makemigrations` (and `make_migrations*`) refuse a column dropped beside a same-type new column on one table. For a rename, write a `RenameColumn` in a `makemigrations --empty` file; for a real drop + add, pass `--drop-and-add` or call the matching `make_migrations*_with(.., DropAndAdd::Allow)` (`make_migrations_with`, `_for_scope_with`, `_for_app_with`, `_scoped_with`, `_from_with`).
- `MigrateError::Validation` displays its message alone; code matching the `invalid migration:` text must drop the prefix.
- `migrate <target>` on a pending target prints `unapplied` for the later files it rolls back and leaves them out of `post_migrate`'s `applied` list.
- `jwt::decode` refuses a present `exp` / `nbf` that is not a non-negative number (it was read as absent), and honours a fractional one.
- Run `reseal-tenant-secrets --apply` once more after a key rotation done on an earlier release, before removing `RUSTANGO_SECRET_KEY_PREVIOUS`, so operator TOTP secrets are re-sealed.

### Cache counters, dumps and admin inlines

- `InMemoryCache`, `FileCache` and the default `Cache::incr` return an error on i64 overflow instead of saturating, as `DatabaseCache` and `RedisCache` do. `decr(key, i64::MIN)` is an error on every backend, `RedisCache` and `DatabaseCache` included (they used to saturate).
- `dumpdata` writes a JSON column holding JSON `null` as `{"$json": null}`, and a value that is itself a one-key `{"$json": …}` object wrapped once more. `loaddata` unwraps it; plain `null` still loads as SQL NULL (JSON `null` on a NOT NULL column). An older dump whose JSON column holds a one-key `{"$json": …}` object loads its inner value. Seed fixtures loaded through `rustango::fixtures` are not dumps: they keep the tag literal and `null` as SQL NULL.
- serde_json is built with `float_roundtrip`, so JSON floats parse exactly across the app. Cargo unifies the feature, so every crate in an app that depends on rustango gets it too, with slightly slower float parsing.
- An inline row error in a re-shown admin form is a row with `error` set in `InlineFormPanel::rows`; a custom `form.html` should render it.

---

## 0.61.9

### ORM results that change

`__contains` / `__startswith` / `__endswith` / `like` are now case-sensitive on MySQL (`COLLATE utf8mb4_bin`) and SQLite (`GLOB`), as on PG; use the `i` lookups to ignore case. `__regex` on MySQL is now case-sensitive. `concat()` on PG now returns NULL when an operand is NULL. A two-operand XOR keeps a row whose other operand is NULL (NULL counts as false). A DISTINCT `values()` ordered by an unprojected column is now distinct over that column too. PG `dates()` / `datetimes()` ignore the session time zone.

### Migrations

`makemigrations` drops proxy models from the snapshot and refuses a new composite FK to columns with no primary or unique key in the same column order; add `unique_together` on the target. `migrate --fake <name>` refuses a tenant migration without `--all-tenants`, and a registry one with it; `migrate --system` or `--all-tenants` without `--fake` is an error.

### Auth and HTTP replies

- Tenant admin login and change-password pages show only messages they signed; a hand-built `?error=` / `?ok=` link shows nothing.
- Member SSO failure pages answer 400, 403, 404, 500, 502 or 503 instead of 200, with `Cache-Control: no-store`. Monitoring that keyed on the 200 body should key on the status.
- Admin and console pages send `Cache-Control: private` and `Vary: Cookie`; console and dressed error pages also `no-store`. Tenant JWT routes and the MCP token endpoints send `no-store` and `Pragma: no-cache`.
- Bearer 401s carry `WWW-Authenticate: Bearer`, and the scheme is case-insensitive, so `bearer <token>` now authenticates.
- `EtagLayer` touches only GET and HEAD; a write's reply is never a 304.
- `resolve_url` returns only same-site URLs: `http(s)://…` and `//host` now fail with `UnknownName`. Check an absolute target with `url_has_allowed_host_and_scheme` and `redirect` to it directly.
- `reverse` fills a `{*rest}` catch-all from the key `rest` and keeps its `/`.
- MCP: at most 8 open SSE streams per agent and 256 per tenant per process, else 429; tune with `RUSTANGO_MCP_SSE_PER_AGENT` / `RUSTANGO_MCP_SSE_PER_TENANT` (`0` is no cap).
- `JwtBackend::issue` cannot see a logout-all stamp, so a token it mints in that second is refused; mint with `issue_for_user` there.

---

## 0.61.8

### Data ops, uploads, views and Debug output

`add-data-op` without `--to` now chains onto the last tenant file and its snapshot; pass `--scope registry` for a registry one. Uploads named like `.html` or `.svg` are now refused when the allow-list is empty, as `x.html` is. A CreateView `success_url` placeholder is read back from the saved row; when it cannot be filled (a NULL value), the redirect goes to the path before the first placeholder instead of a 500. A JSON string sent for a Json field is stored as a string on the serializer path and in `ModelFormFor::from_json` (`"42"` is no longer a number). A `blank` String field with `choices` or `validators` now accepts `""`. The admin change-password page, and an `OnAuthSuccess` hook error (502), no longer show the error text unless `RUSTANGO_DISCLOSE_ERRORS` is on. `{:?}` of `Operator`, `User`, `AdminUser`, `Agent`, `ApiKey`, `DatabaseUrlBuilder` and `Cast<EncryptedString>` prints `[redacted]` for the secret; `CastValue` gains `const SECRET: bool = false`.

### Default bind is loopback off prod and staging

With neither `RUSTANGO_BIND` nor `[server] bind` set, `Cli` and the tenancy `ServerConfig` now bind `127.0.0.1:8080` unless `RUSTANGO_ENV` is `prod` or `staging`. A container on another tier must set `RUSTANGO_BIND=0.0.0.0:8080`.

### Serializer serde attributes, Basic gate throttle, JWT sessions, tenant SSO egress

`#[derive(Serializer)]` now applies `#[serde(rename/rename_all/skip/skip_serializing/skip_serializing_if/skip_deserializing)]`: JSON keys, `writable_fields()` and accepted input keys follow the serde names, so clients of a renamed field must use the new key. `protect_with_basic_auth` now answers 429 after repeated wrong passwords. `JwtBackend` tokens with an `iat` (all new `issue*` and `JwtLifecycle` tokens) are refused after the user's `sessions_revoked_at` or `password_changed_at`; tokens without `iat` still work until expiry and log one warning. Tenant-owned `SsoProvider` rows no longer use `RUSTANGO_OUTBOUND_ALLOW`; put an internal IdP in a shared provider, or list it in the new `RUSTANGO_TENANT_OUTBOUND_ALLOW`. `168.63.129.16` and `fd20:ce::254` are now always refused. `check --deploy` warns when the secret key comes from the dev key file. With `run-server --apex`, a console-created tenant with a blank host gets `<slug>.<apex>`.

### Probes, HTTP/2 hosts, short JWT keys, tenant CLI exit code

With `with_health()`, `/health` and `/ready` no longer get the Host check or the HTTPS redirect. HTTP/2 requests now pass `allowed_hosts` by `:authority` instead of getting 400. `jwt::decode*` returns `JwtError::Decode` for a key under 32 bytes. `create-tenant` now exits non-zero when tenant migrations fail; rerun it with `--resume`. A blank `DATABASE_URL=` now falls through to the `DB_*` vars. A repeated `vary_on` header changes the page-cache key, so those pages miss once.

### Refusals instead of silent data loss

`update()`/`delete()` on a queryset with `join`/`join_sub`/`join_lateral` now return `QueryError::JoinDml`; narrow the write with `where_in_subquery` instead. `migrate --squash` refuses while models have unmigrated changes: run `makemigrations` first. In a tenancy dir `makemigrations --empty` now chains onto the last tenant file; pass `--scope registry` for a registry one. A renamed M2M `through` is still a drop and create (its rows are not kept, and `makemigrations` warns), since swapping one M2M for another between the same models looks the same; write a junction rename by hand as a `RenameTable` in a `makemigrations --empty` file. `Model::bulk_insert_on` still sends one statement; past the bind cap use the pool `bulk_insert`, which now chunks.

### Error pages keep the framework's own HTML pages

With `[errors] enabled = true`, an HTML 4xx/5xx from the admin, tenant admin, operator console or generic views now passes through as rendered. A plain-text or JSON error from them is still dressed. On the admin add form, a blank NOT NULL non-text field with a column default now takes that default instead of failing.

### run-server flags and the dev secret key

`run-server --bind/--apex` now apply, and an unknown flag after the server verb fails instead of being ignored. With `RUSTANGO_SECRET_KEY` unset on the dev or test tier, every binary (server, worker, `manage`, tests) seals and opens with a key saved in `var/.rustango_secret.key`, found from the working directory up to the Cargo workspace root and created in that root. Once you set `RUSTANGO_SECRET_KEY`, values the file sealed open only with `export RUSTANGO_SECRET_KEY_PREVIOUS="$(base64 < var/.rustango_secret.key | tr -d "\n")"`; then run `reseal-tenant-secrets --apply`.

### Operator console: optional TOTP

Nothing changes until an operator enrolls or `RUSTANGO_OPERATOR_REQUIRE_TOTP=1` is set. The console creates `rustango_operator_totp` in the registry on its first sign-in (or `migrate` does); if the registry role cannot create it, sign-in uses the password alone until `migrate` creates it (refused under `RUSTANGO_OPERATOR_REQUIRE_TOTP=1`); if the table exists but cannot be read, sign-in is refused. Enrolling needs `RUSTANGO_SECRET_KEY`; `reseal-tenant-secrets` does not reseal these secrets yet, so keep `RUSTANGO_SECRET_KEY_PREVIOUS` set while enrolled operators re-enroll after a key rotation.

### Database URL from DB_* vars; 0.62.0 flips the precedence

`manage`, `migrate` and the server now also connect from `DB_DRIVER` / `DB_HOST` / `DB_PORT` / `DB_USER` / `DB_PASSWORD` (or `DB_PASSWORD_FILE`) / `DB_NAME` / `DB_PARAMS` when `DATABASE_URL` is unset. If you set both, `DATABASE_URL` still wins and a startup warning names it; **from 0.62.0 the `DB_*` vars win**, so keep one style. Setting both `DB_PASSWORD` and `DB_PASSWORD_FILE` is an error. "No database" errors now name both styles.

### manage: custom commands reserve their names

A `register_command!` or `Cli::command` verb that matches a built-in verb, or another command, makes `Cli::run` fail at startup. Member SSO on a host like `localhost.example.com` now builds an `https` callback.

### Webhook retries and page purges

A webhook answered 429 or 503 with `Retry-After` now waits that long (up to an hour) before its retry. `CachePageLayer::invalidate` now purges every variant of the path, and each cached GET reads one extra small cache key.

### Admin: bounded audit facets

`/__audit?facet_show_all=<col>` lists at most 200 values, then "+N more"; filter the feed to reach the rest. A tenant admin custom view on a table the user cannot see is now a 404 from the view, not an unmounted route.

### Operator console: shared SSO form errors are HTML

A refused shared-provider add now returns the console page (400) with the error, not a plain-text body. Successful changes redirect to `/sso-shared?notice=…`.

### Table comments, MCP scheme, facet cap

A model with `db_table_comment` gets a `makemigrations` warning: file migrations still do not write it, so add a data migration with the comment statement. MCP discovery on `*.localhost` / `[::1]` now says `http`; set a trusted `X-Forwarded-Proto` if a TLS proxy fronts it. The admin list's "show all" facet stops at 200 values.

### Startup line, Job methods, `make_empty`, MCP agent key

The `server listening on http://…` line on stderr is gone: every serve path now logs `listening on http://…` at INFO under the `rustango::server` target, so a script that waits for the old text, or an app with no tracing subscriber, sees nothing. `Job` gains the provided methods `max_attempts(&self)` and `retry_delay(&self, u32)`; a job type that also has an own trait method of that name gets an ambiguous-call error. The public `migrate::make_empty(dir, name)` now chains onto the last tenant-scope file, not the dir's last file; use `make_empty_in_scope` for a registry one. Off the prod tier with `RUSTANGO_SESSION_SECRET` unset, MCP agent tokens are signed with the tenant session key in `./var/`, so they survive a restart.

## 0.61.7

### Admin: no self-deactivation

Saving your own user row with `active` off is refused with a form error; ask another admin. A ViewSet on a model with admin `change`/`delete`/`view` hooks logs a warning: 0.62.0 will run those hooks on update, delete and read.

## 0.61.6

### Error pages (opt-in)

New `rustango::errors` and `[errors]` settings; nothing changes until you enable them. `Settings` has a new public `errors` field, so a `Settings { .. }` literal without `..Default::default()` stops compiling.

### Jobs: unregistered in-memory jobs are dead-lettered

`InMemoryJobQueue` now passes a job with no registered handler to `on_dead_letter` (error `no handler registered`, 0 attempts). It was dropped before; the DB queue is unchanged.

### HTTP middleware

`SslRedirectLayer::exempt` still matches raw prefixes, but warns when `/health` exempts `/healthz`; 0.62.0 will match whole segments only, so list such paths explicitly. `RedirectMap` answers POST, PUT and others with 308/307 instead of 301/302. `CompressionLayer`'s `deflate` is now zlib-wrapped, as browsers expect.

### Tenancy: path-prefix routing and REST claims

`server::Builder` now sends an apex request the console does not serve, under an active tenant's `path_prefix`, to that tenant; the console's own routes always win, and a shadowed prefix logs one warning. The prefix lookup is cached like host lookups. REST writes to `rustango_orgs` / `rustango_org_hosts` now validate and lowercase host, path prefix and port like the admin, and answer `409` for one another tenant holds.

### Template views hide credential columns

`ListView`, `DetailView`, `DeleteView`, `UpdateView` and the bulk-delete confirm page no longer put `password_hash`, `password` or `database_url` into the Tera context unless `.fields()` (or UpdateView's field list) names them. A template that shows a column literally named `password` or `database_url` on purpose must now list it in `.fields()`. UpdateView and the bulk-delete confirm page still carry columns outside their list; one warning per process names those views, as a later release will drop the columns.

### Index the inline FK column

An admin inline with `max_num` now recounts its rows inside the save transaction. On MySQL that is a locking read of the parent's child rows; without an index on the inline's FK column it locks the whole child table until the save commits, so index that column.

### CLI and config

`audit-cleanup --days 0`, `--keep-last 0` or a negative N deletes every audit entry, so it now refuses without `--yes`; add `--yes` to a job that means it. `Cli` management verbs (`dumpdata`, `migrate`, …) log to stderr, so their stdout holds only their output; `runserver` still logs to stdout. A tenancy project's `startapp` is now the tenancy one, so `--with-manage-bin` writes the tenancy `manage` bin.

`[database] pool_max_size`, `pool_acquire_timeout_secs`, `pool_idle_timeout_secs` and `pool_max_lifetime_secs` of 0 are ignored with a warning, as their env vars already were. An all-digit or `true` `RUSTANGO__*` value fills a string field as text, and a bad override fails as `ConfigError::EnvOverride` instead of `Shape`.

### Nonced pages and the page cache

Behind `CachePageLayer` placed outside the CSP nonce layer, a page whose CSP names a nonce is no longer cached (`x-cache-status: BYPASS`). Mount the cache inside the nonce layer to keep caching it.

### MCP notifications per tenant

SSE streams read their tenant's channel. Send with `mcp::notifications::send` (the `notify_*` helpers do); a frame sent straight to `notifications::bus()` now reaches only in-process observers, not streams.

### OpenAPI viewers

Nested under a prefix, `/docs` and `/redoc` fetch `<prefix>/openapi.json`, no longer the root `/openapi.json`. The pages pin Swagger UI 5.34.0 and Redoc 2.5.4.

### Testkit and macros

`TestClient` now panics on an invalid request header it used to drop. A failed or over-16 MiB response body still reads as empty, with a warning; 0.62.0 will panic there too. `Tenant::for_test` is deprecated: use `Tenant::for_test_sqlite(org, pool)`, `Tenant::for_test_mysql(org, pool)` or `Tenant::for_test_pools(org, &pools).await`. A `generic_has` on a model whose PK column is not `id` now joins on that column; set `self_pk_column = "id"` to keep the old join. New warnings for unknown index columns and `#[rustango::main]` arguments are planned to become errors in 0.62.0.

## 0.61.5

### ViewSet OpenAPI: Binary is hex

ViewSet specs now give Binary fields `format: hex` instead of `byte`; the wire format was always hex. A client generated from an older spec that base64-encodes these fields was wrong before; regenerate it.

### MCP agent secrets are rate limited

After `[auth] login_ip_limit` failed agent secrets from one IP, the MCP token endpoints and raw-key bearer answer `429` with `Retry-After`. They count per IP in their own bucket, apart from human logins; behind a proxy mount `RealIpLayer::trust_proxies(...)`, or every client shares the proxy's bucket. A passphrase (non-base64) `RUSTANGO_SESSION_SECRET` still signs agent tokens but warns; 0.62.0 will refuse it, so set `openssl rand -base64 32`.

### `Cookie::build` encodes `;`

A `;` in a cookie's name, value or attributes is written as `%3B`; read it back with a percent-decode if you stored one.

### The bootstrap walk creates declared indexes

`apply_all` / `apply_all_pool` now also create `#[rustango(index)]` and `unique_together` indexes. One that cannot be built (a MySQL TEXT column) warns now and is skipped; a later release refuses it, as `migrate` does.

### MySQL and SQLite tenant runs send migrate signals

`migrate_tenants_db` / `migrate_one_tenant` now send `pre_migrate` / `post_migrate` once per tenant on every backend, so those receivers run for MySQL and SQLite tenants too.

### `reverse_has` follows `self_pk_column`

Instance helpers now filter on `self_pk_column`, and an omitted one means the model's primary-key column rather than `id`. Only a relation whose FK targets a non-PK column, or a model whose PK column is not `id`, sees a change.

### A tenant URL that reaches the registry by another name warns

Provisioning still accepts it but logs and shows a warning. Give such a tenant its own database: a later release refuses it.

### `org_edit::Applied` has a `warning` field

A struct literal of `Applied` needs `warning: None`; matching code is unaffected.

### Postgres database-mode tenants open a second pool

`TenantPools::acquire`, which the `Tenant` extractor uses, takes from a held-connection pool of its own, with no idle connections. Budget up to twice `database_pool_max_connections` per busy tenant on its server.

### Schema tenants missing tables warn

A tenant schema without a tenant table that `public` has logs a warning when its pool is built. Run `migrate-tenants` for it: a later release stops falling through to `public`.

### Purge clears tenant cache keys you register

Call `rustango::tenancy::decommission::clear_on_purge(cache)` at boot for each cache with `ScopedCache::for_tenant` entries; a purge then deletes them.

### Storage: `save_stream` and `load_stream`

New trait methods with defaults, so existing backends compile. A wrapper around another `Storage` must forward both, or it buffers whole objects and refuses `create_only`.

### Admin and serializer links encode string keys

Admin links and `serializer::hyperlink_url` / `hyperlinked_to_value` write the key percent-encoded (`a/b` becomes `a%2Fb`); integer and UUID keys are unchanged. A GET on the edit form without change permission now redirects to the detail page instead of rendering the form.

### Custom admin views that shadow a built-in route warn

A suffix such as `{id}` or `{id}/edit` still mounts but logs a warning; rename it, as a later release skips it like `{pk}`.

## 0.61.4

### Schema names equal to a database role are refused

`create-tenant` and `migrate-tenant-storage` reject a schema named like any role. An existing tenant in such a schema keeps working but shadows that role's `public` tables; move it to another schema.

### ViewSet: FK targets are checked, echo needs `retrieve`

A body FK to a row hidden by the target's global scopes or soft delete is now a `422`, unless an update resends the value the row already holds. A caller without the `retrieve` codenames gets only `{"<pk>": …}` back (bulk: one per row) instead of the full row.

### Admin lists with a `view` hook read the whole scope

Each list request reads every row its filters and search match, all columns, and runs the hook on each. Past 10 000 rows (`Builder::view_hook_scan_cap`) the total, facets and date strip are hidden and a warning is logged once per table. For big tables, prefer `register_admin_queryset!`, which filters in SQL.

### Generic relation reads hide scoped-out rows

`get_object` and the reverse generic helpers now return what a `QuerySet` returns. To read hidden rows, query the model with `without_global_scopes()`.

### `cache_page` bypasses `X-Api-Key` requests

Such responses are no longer cached. A route that is truly public can opt back in with `cache_authenticated(true)`.

### More audit rows for FK side effects

Rows an `ON DELETE SET NULL` / `SET DEFAULT` changes in an audited model now get an `update` entry, and a `truncate` adds a bulk `delete` entry for each audited table it takes rows from through FKs. On MySQL/SQLite, rows a truncate sets through `SET NULL` / `SET DEFAULT` get no entry.

### MySQL: translation keys become case-sensitive

The first `migrate` runs `ALTER TABLE rustango_translations MODIFY COLUMN` on `locale` and `key` when they ignore case. After it, `Key` no longer matches a `key` override. This needs the ALTER privilege on that table; without it, `ensure_table_pool` logs a warning once per pool and the keys stay case-insensitive.

### PG: one migrate lock per schema

A schema-mode tenant's migrate takes its own advisory lock; the registry keeps the old key. During a rolling upgrade, do not migrate the same tenant from 0.61.3 and a newer release at once: they no longer share a lock.

### `check --deploy` has new prod warnings

An unset or `console` `[mail] backend` now warns on the prod tier. Set `smtp`, or `null` if the app sends no mail. `"*"` in `allowed_hosts` or `cors_allowed_origins` and an unset `request_timeout_secs` warn too.

### `FileCache` permissions

New cache directories are 0700 and entries 0600. An existing directory keeps its mode; `chmod 700` it, since entry files hold keys in clear.

### `DynamicForm` URL and email answers

A `url` answer with a `javascript:`, `vbscript:` or `data:` scheme is refused. Other non-http(s) URLs, and emails that `validate_email` or `SmtpMailer` would refuse, are still accepted with a `rustango::forms` warning; a later minor release will refuse them.

### WebSocket peers must answer pings

`ws_handler` now closes a socket that sends no frame within one `keepalive` after a ping. Browsers answer pings on their own; a custom client must too. A send that stalls past `max(keepalive, 10 s)` also closes it, so a short keepalive does not drop slow readers.

## 0.61.3

### `[cache] backend` should be a known lowercase name

Use `memory`, `null` / `none`, `file` (with `file_cache_dir`), `redis` or `db`. Anything else now logs an `error` from both resolvers and still falls back to an in-memory cache. A later minor release will refuse it.

### Slack plain strings are sent literally

A string payload no longer renders Slack markup such as `<@U123>` or `<url|label>`. Send a JSON object (`{"text": …}` or `blocks`) to keep markup; objects pass through unchanged.

### Access-log query redaction is word-based

`redact_query_params` entries now match any key containing them as words (`client_secret` also hides `x-client-secret`), long names also match inside joined keys (`accesstoken`), and the defaults are wider. Logs may show `[redacted]` for keys like `sort_key`, `zip_code` or `tokenizer` that were visible before.

### Mail test doubles check addresses

`InMemoryMailer`, `ConsoleMailer` and `FileMailer` return `MailError::InvalidMessage` for an address `SmtpMailer` refuses, so a test sending such mail now fails.

### `derive(Form)` refuses non-finite floats

`NaN` or `inf` in an `f32` / `f64` field is now a field error.

### Uploads and media sweeps

`with_uploads` / `StaticFiles::user_content` now sends uploaded `.js`, `.css` and `.wasm` as untyped downloads; serve your own assets from a plain static mount. `purge_pending` never deletes rows younger than 1 h 15 min; an `UploadIntent::ttl` over 1 h is kept but logs a warning, since its row may be purged before the URL expires. `purge_orphans` and `purge_pending` purge at most 10 000 rows per call (call again when you get 10 000), and `purge_orphans_dry_run` returns at most 10 000.

### Jobs: `last_error` is cut to 64 KiB

A retry stores at most 65,535 bytes of the error on every backend; read full errors from your logs or dead-letter callback.

### Forms: stricter checkboxes and JSON null

A `DynamicForm` boolean with a value other than `true/false/1/0/on/off/yes/no` is now a validation error. `ModelFormFor::from_json` refuses `null` on a NOT NULL Bool.

### Admin create: absent defaulted fields

A create POST that leaves out a field with a column default now stores the default; a field sent empty still stores `""` or NULL.

### Array fields read a JSON array whole

A form value for an `Array` field that parses as a JSON array (`["a,b", "c"]`, `[1, 2]`) is read item by item; other text still splits on commas.

### `signals::clear_all` clears m2m and admin receivers

It now also empties `signals::m2m` and `signals::admin`. Re-connect those after calling it if you relied on them staying.

### SSO: stale links and discovery failures

A sign-in link created more than 5 minutes before its local account now logs a warning (ids only) and still signs in. `rustango::sso::link::set_stale_links(StaleLinks::Drop)` deletes such links instead; use it only when account `created_at` values are not imported or backfilled. A failed OIDC discovery is now reused for 30 s before the next login retries it.

### MCP: unique keys on agent grants

The next `migrate` adds unique indexes on `rustango_agent_grants (agent_id, skill_id)` and `rustango_agent_skill_permissions (skill_id, permission_codename)`. If duplicate rows exist, `migrate` stops before any DDL and names the table. Keep the oldest row per key, then run it again (PostgreSQL, MySQL and SQLite):

```sql
DELETE FROM rustango_agent_grants WHERE id NOT IN
  (SELECT keep FROM (SELECT MIN(id) AS keep FROM rustango_agent_grants GROUP BY agent_id, skill_id) AS k);
DELETE FROM rustango_agent_skill_permissions WHERE id NOT IN
  (SELECT keep FROM (SELECT MIN(id) AS keep FROM rustango_agent_skill_permissions GROUP BY skill_id, permission_codename) AS k);
```

## 0.61.2

### SQLite: JSON column equality compares values

`filter(data = json)` on SQLite now matches `1` to `1.0` and objects in any key order, as PostgreSQL and MySQL do; a filter that relied on text equality may match more rows.

### MySQL: correlated `IN` over the written table

In `update()` / `delete()`, a `where_in_subquery` over the same table that uses `outer_ref` now returns MySQL error 1093. Before, it ran but could see rows the same statement had already changed. A `where_exists` / `where_not_exists` with `outer_ref`, placed directly in the write's filter, still runs.

### Deletes that cascade to audited models

Such a delete now runs in a transaction and first reads (and locks) the rows it will cascade to. Cascade audit happens on pool / transaction paths (`delete_pool`, `PoolTx`, `PoolConn`); a raw sqlx executor still runs the plain DELETE and logs a one-time warning.

### PostgreSQL `IN` lists compile to `= ANY($1)`

Code that inspects compiled PG SQL sees `col = ANY($1)` with one `SqlValue::Array` bind instead of `col IN ($1, …)`. Results are the same.

### Schema-mode tenants get a second pool

`TenantPools::acquire` (and so `Tenant`) takes its connection from a per-tenant pool, not the registry pool. Budget `2 * max_cached_scoped_pools * scoped_pool_max_connections` connections on the registry server.

### `migrate-tenant-storage --to schema` creates the schema first

It refuses a target schema that already exists, before the tenant goes offline, and drops the empty schema again if the move fails.

### Admin edits of tenants are checked

Saving a `rustango_orgs` or `rustango_org_hosts` row in the generic admin now refuses a host, path prefix or port another tenant uses, and stores hosts lowercased.

### Webhook receivers: move to signature v2

Verify `X-Webhook-Signature-V2` with `webhook::verify_delivery` and drop repeated `X-Webhook-Id`s within its `max_age`. The body-only `X-Webhook-Signature` stays for now but does not stop replays.

### `rustango_jobs` gets a `queue_name` column

`PgJobQueue::ensure_table_pool` adds it. With a hand-written migration, add `queue_name` (`TEXT`, `VARCHAR(255)` on MySQL) before naming a queue. Once the column exists, unnamed queues no longer run jobs of named ones.
Old workers ignore the column and still run named jobs: drain them before you dispatch on a named queue.

### Schema-mode creates check `CREATE` on the registry database

A registry login without it is now refused before `CREATE SCHEMA`, with the `GRANT` to run.

### `render_generic_fk_link` is deprecated

It renders a root-relative link with no permission check. Look up the target with `ContentType::by_id` and build the link under your own prefix.

### Audited bulk actions: prefer `register_tx_action`

A `register_action` handler writes on its own connection, so its audit rows are best effort. `register_tx_action` takes `&mut PoolTx` and audits in the same transaction; write only through that transaction (a second connection can deadlock a single-connection SQLite pool).

### `ModelForm` over a user table

Call `.acting_superuser(user.is_superuser)` so a non-superuser cannot set the table's registered superuser-only fields (the tenant `rustango_users` locks `is_superuser` and the password); without it the form locks nothing.

### Generated `main.rs` prints errors with Display

New projects wrap the `Cli` in `async fn run()` and print its error with `{e}`. Existing projects can copy that shape to stop `Validation("…")` output.

### API keys get a new stored hash

New keys are stored as `hmac-sha256v2$…` and do not verify on 0.61.1 or older; existing `hmac-sha256$…` keys keep working on both.

## 0.61.1

### Scaffold taglines lose their brackets

`cargo rustango new` now writes `tagline = "dev"` / `"staging"`, not `"(dev)"` / `"(staging)"`. Existing projects keep theirs; edit the line to match.

### `BrandSettings` has a new `logo_path` field

A struct literal of `BrandSettings` needs `..Default::default()` (or the new field).

### MySQL 5.7 no longer gets JSON casts

JSON binds are cast only on MySQL 8.0+ (and not on MariaDB); MySQL 5.7 is not supported.

### MySQL M2M junctions keep an `i32` / `i16` pk's width

New auto junctions over such pks get `INT` / `SMALLINT` columns, not `BIGINT`, which MySQL refused as a foreign key. Existing junctions are unchanged.

### Forwarded proto and host are read from the right

Behind `trust_proxies`, a comma list in `X-Forwarded-Proto` / `X-Forwarded-Host` now yields the value of the outermost trusted proxy: one value is skipped per trusted hop in `X-Forwarded-For`. Before, the first (client-sent) value won.

### Template views are `private` to shared caches

Their pages carry the CSRF token, so they now send `Cache-Control: private` (any `public` is dropped) and `Vary: Cookie`.

### `create-api-key` needs the server's key

Set `RUSTANGO_SESSION_SECRET`, or start the server once so it writes the dev key file; the verb no longer creates one.

### `api::create_tenant` goes through the provisioning engine

A failed migration now returns `TenancyError::Validation`, not `TenancyError::Migrate`. With a database URL or schema the text carries the cause; on a saved server everything is rolled back and the cause is in the run log.
Run the registry migrations (the provisioning-runs table) before calling it: the run record is no longer best effort, so a missing table fails the create, as on the CLI.
`provision_tenant` given a project root now applies `migrations/` and every `<app>/migrations/` under it; a flat migrations dir works as before.

## 0.61.0

### Built-in logo is square

`/__static__/rustango.png` and `icon.png` now serve a 256 px / 64 px square logo instead of the wide banner. A custom template sized for the banner may need new image dimensions.

### Tenant database URLs are resolved and may be sealed

`TenantPools::new` resolves `env://` and `enc:` references; literal URLs work as before. With `RUSTANGO_SECRET_KEY` set (use 32 or more random bytes), new password URLs are stored sealed; without it they are stored in plain text with a warning, unless `require_sealed_secrets()` / `RUSTANGO_REQUIRE_SEALED_SECRETS=1` refuses them.
To rotate the key, move the old one to `RUSTANGO_SECRET_KEY_PREVIOUS`, set the new one, run `reseal-tenant-secrets --apply`, then drop the old key.
That verb re-seals tenant URLs, saved server passwords and SSO client secrets (shared and per tenant). `EncryptedString` casts open with the previous key too, but your own models' encrypted columns are not rewritten: re-save them before dropping the old key.
Rolling back to 0.60.x leaves `enc:` rows unreadable there: edit those tenants back to a literal URL first.
Create, edit and `migrate-tenant-storage` refuse a URL of another backend or an unresolvable reference; `api::create_tenant` now probes the tenant database before writing.

### New registry table `rustango_db_servers`

Run `makemigrations` then `migrate` to create it. A server password is stored only sealed, so saving one needs `RUSTANGO_SECRET_KEY`.
New servers use TLS `require` unless saved with `disable` or another mode; a server without TLS needs `--tls disable`. `reseal-tenant-secrets` also re-seals server passwords, so the table must exist before it runs.

### New registry table `rustango_tenant_databases`; `ProvisionRequest` reshaped

Run `makemigrations` then `migrate` to create the table. `ProvisionRequest.mode`, `database_url` and `schema_name` are now one `storage: TenantStorage` (use `ProvisionRequest::database`, `::on_server` or `::new`); `ProvisionStep` has new variants and is `#[non_exhaustive]`, so a match needs a wildcard arm.
`CreateTenantOpts` has a new `database_server` field: add `..Default::default()` to a struct literal. `Dialect::create_database_sql` takes a second `Option<&Collation>` argument; a custom dialect overriding it must add it.
A saved-server create needs `RUSTANGO_SECRET_KEY`: the tenant login it creates is stored only sealed.
`backend` is `Option<BackendKind>` in `ProvisionRequest`, `CreateTenantOpts` and `WebhookConfig`: `None` (the default) takes the registry's, and any other value is refused.
`UrlPolicy` has a new `Server(name)` variant, so an exhaustive match needs an arm.
`create-tenant --database-url` without `--mode` now means database mode; `api::create_tenant` refuses a database URL or server in schema mode. Database mode on a saved server returns `Err` when migrations fail, since the tenant was removed again.

### New tenant projects mount provisioning

`cargo rustango new --template tenant` now adds `.with_tenant_provisioning("migrations")` to `main.rs`; delete the line to keep the console read-only. Existing projects add the call themselves to get **New tenant** and **Database servers**, plus `RUSTANGO_SECRET_KEY` in their env.

### First admin fields

`ProvisionRequest`, `ProvisionOutcome`, `CreateTenantOpts` and `ProvisionPayload` have a new `first_admin` (payload: `admin_email`, `admin_username`) field, and `ProvisionStep` a `CreateAdmin` variant: struct literals need `..` defaults and an exhaustive match needs an arm.
`Provisioner` offers first admins only with `with_first_admin_handover`; the standard `Builder` sets it, signing links with the tenant session secret. The tenant's change-password page now also takes a set-password link without a session.
`tenancy` now enables `auth_flows`. Without `sso` the admin's email is not stored, so `set-password-link` mails only a username that is an email.
`create-tenant --admin-email` and `set-password-link` no longer create a tenant session key: set `RUSTANGO_SESSION_SECRET`, or start the server once in dev.

### `TenantPoolInvalidator::tenant_secrets` has no default

A custom implementor must return its `TenantSecrets`; the old default ignored `require_sealed_secrets()`.

### `Dialect` has server DDL methods

`create_database_sql`, `create_login_sql`, `grant_database_sql` and friends have defaults; a custom `Dialect` with a method of the same name must rename it.
The same goes for `alter_login_password_sql`, `discard_old_password_sql`, `tenant_rights_sql`, `database_sessions_sql` and `end_sessions_sql`.

### A blank `RUSTANGO_SECRET_KEY` is unset

It no longer seals anything. Values it sealed still open with `RUSTANGO_SECRET_KEY_PREVIOUS` set and empty: set a real key and run `reseal-tenant-secrets --apply`.

### Purge of a server-made tenant; purge and rotation runs

`purge-tenant` and the console drop a database rustango made on a saved server as that server's admin, with its login and record; it is refused, changing nothing, when the tenant's URL no longer names that database. Brought databases behave as before.
With a provisioning console, **Purge** opens a recorded run and redirects to its page instead of flashing the result; `purge-tenant` prints each step.
`RunKind` has `Purge` and `RotatePassword` and is `#[non_exhaustive]`, so a match needs a wildcard arm. `TenantProvisioner` has `purge_in_run` and `rotate_password_in_run`, with defaults that refuse.

### `passkey` uses `p256` 0.14

`passkey::verify::cose_es256_key` returns a `p256` 0.14 `VerifyingKey`. If you use that key with your own `p256`, move it to 0.14 too (`to_encoded_point` is now `to_sec1_point`).

### `S3Storage::new` takes the config and the keys apart

`S3Config` lost `access_key_id` / `secret_access_key` and is `#[non_exhaustive]`:

```rust
// before: S3Storage::new(S3Config { bucket, region, endpoint, access_key_id, secret_access_key, path_style })
S3Storage::new(
    S3Config::new(bucket, region).with_endpoint(ep).with_path_style(true),
    S3Credentials::new(key, secret), // .with_session_token(t) for STS keys
)
```

### `purge_pending` soft-deletes before it deletes the object

When the storage delete fails, the pending row is left soft-deleted, so `get` no longer returns it and `finalize_upload` reports it missing; the next `purge_pending` or `purge_orphans` retries it.

### `Debug` output hides secrets

Code that read a token, password or `database_url` out of `{:?}` output (e.g. in a test) must read the field instead.

### `CreateView` / `UpdateView` need a field list

`for_model` takes the write allow-list and `.fields()` is gone from both. Other posted keys are ignored; on update an unsent listed field keeps its value, except a `bool`, which is `false` (unticked checkbox).

```rust
// before
CreateView::for_model(Post::SCHEMA).fields(&["title", "body"])
UpdateView::for_model(Post::SCHEMA)
// after
CreateView::for_model(Post::SCHEMA, &["title", "body"])
UpdateView::for_model(Post::SCHEMA, &["title", "body"])
```

### `PoolTuning` and `DatabaseSettings` are `#[non_exhaustive]`

Struct literals, `..Default::default()` included, no longer compile outside rustango. Start from the default and assign.

```rust
// before
let t = PoolTuning { max_connections: Some(20), ..Default::default() };
// after
let mut t = PoolTuning::default();
t.max_connections = Some(20);
```

### `CreateView` fills an unsent defaulted field

A listed field with a column default that the POST omits is no longer a "required" error; the row gets the default. An empty value is still sent, so it is still checked.

### `ViewSet` needs a field list

`for_model` takes the list of fields responses render and bodies may write, and `.fields()` is gone. The derive needs `fields = "…"`, even with a serializer, which still narrows the list.

```rust
// before
ViewSet::for_model(Post::SCHEMA).fields(&["id", "title"])
ViewSet::for_model(Post::SCHEMA)                    // every column writable
#[viewset(model = Post, serializer = PostSerializer)]
// after
ViewSet::for_model(Post::SCHEMA, &["id", "title"])
#[viewset(model = Post, fields = "id, title", serializer = PostSerializer)]
```

## 0.60.12

### `makemigrations --merge` refuses conflicts

A merge where both branches changed one object differently now fails and lists the conflicts; reconcile the branch files, then merge again.

### `migrate --squash` refuses hand-written ops

A pending file with a data op, a callback or a rename now stops the squash; fold such files by hand.

### `migrate <target>` applies earlier pending files

A pending file sorting before the newest applied one (a merged branch) now applies when it is at or before the target; it used to be skipped.
`migrate <target>` orders by file name, so going back to a target also unapplies sibling-branch files that sort after it.

### `ForeignKey::get` follows `on`, and join aliases must be unique

With `#[rustango(on = "num")]`, `get_on` / `get_pool` load the parent whose `num` equals the key (not its PK) when every FK to that model uses the same `on`. A `.join()` reusing a relation lookup's or `select_related` alias now fails at compile with `QueryError::DuplicateJoinAlias`; rename the alias. A `.join()` to the same table on the same columns as the lookup's join is still reused.

### `OAuthError::BadStatus` body is the error code

`body` now holds only the provider's OAuth `error` code (e.g. `invalid_grant`), or is empty. Code that parsed the full body should match the code instead.

### `__week` on MySQL and SQLite returns the ISO week

It used to be MySQL mode 0 (Sunday start, 0–53) and SQLite `%W`. 2023-01-01 now gives 52 on every backend; adjust stored week numbers or filters written for the old values.

### `check --deploy` checks MySQL time zone tables

A new warning appears when they are not loaded; load them with `mysql_tzinfo_to_sql` if you use `trunc_with_tz` with zone names.

### SQLite `select_for_update` needs `write_transaction`

A `transaction_pool` transaction on SQLite takes no lock when it reads, so two workers can claim one row and the second UPDATE fails with `SQLITE_BUSY`. Open it with `rustango::sql::write_transaction(&pool)`; on PG and MySQL it is the same as `transaction_pool`.

### Upserts with no update columns fail before the database

On PostgreSQL and SQLite they return `ExecError::Sql(SqlError::EmptyUpdateSet)`, as MySQL did, instead of a driver syntax error. Use `insert_or_ignore` for "insert, skip conflicts".

### MCP audit hides more arguments

Tool-call audit rows now redact any argument whose key contains `key`, `session`, `cookie`, `jwt`, `bearer`, `credential(s)`, `passphrase`, `pwd` or `pin` as a word (for example `cache_key`).

### Admin returns 503 when it cannot read the user

The bare admin's login and session gate now answer 503 on a database error (for example before the system migration ran) instead of failing open. Run `migrate` before serving.

### Trailing-dot hosts

A `Host` ending in `.` now matches the same tenant and `allowed_hosts` entries as the host without it; an entry's own trailing dot is ignored.

### Migrate lock: own connection, and a lock file on SQLite

The PostgreSQL/MySQL migrate lock now opens one extra connection outside the pool. File-backed SQLite creates `<db>-migrate.lock` beside the database and serialises concurrent runs on it; where that file cannot be created it warns and runs unlocked.

### Same CHECK name on two tables warns

`makemigrations` warns when two tables share a CHECK name: only one of them is migrated, and MySQL refuses the second. Rename one.

### Derived index names over 63 bytes change

A derived index name longer than 63 bytes now ends in a hash (field-level ones were not capped), so the next `makemigrations` drops and recreates those indexes once.

### `ForeignKey<T>` to a renamed PK column

The FK now references `T`'s PK column, not `id`. SQLite accepted the old target, so `makemigrations` there shows a changed FK.

### `on_delete = "set_null"` needs an `Option` column

A `fk = "…"` / `o2o = "…"` field with `set_null` must be `Option<…>`, as `ForeignKey<T>` already had to be. Make it optional (and migrate) or pick another action.

### M2M `set` reads the source table

`set` on an M2M or generic M2M manager now locks the source row, so a registered source model's table must exist; a test that created only the junction table needs it too. A hand-built `M2MManager` whose junction no registered model declares is not locked and logs a warning.

### `require_auth` sees request extensions

A resolver chain that reads extensions (`PortResolver`) now resolves under `require_auth` instead of answering 404. A request whose `TenantSlug` extension names another tenant than the resolved one gets 403.

### Inactive users list no permissions

`user_permissions_pool` / `user_permissions` return an empty list for an inactive user, and the PostgreSQL `has_any_perm` / `has_all_perms` return `false`. They now make one query per codename.

### Admin reads `Extension<AdminSession>` as the signed-in user

If your own middleware inserts `AdminSession` in front of the admin, the admin's superuser-only field locks now apply to that session. `HmacAuthLayer::sign_port` does not bind a tenant; use `bind_tenants`.

### ViewSet writes apply superuser-only field locks

ViewSets now apply the admin's superuser-only field locks on create and update; without an authenticated superuser those fields are not written. Write them in your own handler if an anonymous or non-tenancy ViewSet needs them.

## 0.60.11

### `csrf_trusted_origins` takes effect

Origins listed in `[security] csrf_trusted_origins` now pass the CSRF Origin check under `Cli::with_csrf` / `with_csrf_config`. Remove entries you did not mean to trust.

### `RUSTANGO_ENV` is normalized

`production`, `PROD` and ` Prod ` all mean `prod`: they load `prod_settings.toml` (a `production_settings.toml` still loads if there is no `prod` file) and turn on JSON logs. `Settings::current_env_tier()` and `session::tier_from_env()` return the normalized name.

### Prod without a config warns

With `RUSTANGO_ENV=prod` and no `config/default.toml`, `Cli::with_settings_from_env` still boots (env-only containers keep working) but warns that no `[security]` layers apply, and `check --deploy` reports it. Ship the `config/` directory to get them.

### Console messages in the URL must be signed

The operator console ignores `?error=`, `?notice=` and `?ok=` unless it added them itself in the last five minutes. Bookmarks or links you built with those keys lose the message.

### PostgreSQL `citext` filters ignore case

`=`, `<>`, `IN` and the other comparisons on a `#[rustango(citext)]` column now match regardless of case, as on MySQL and SQLite.

### MySQL `citext` columns: new collation

New columns get `utf8mb4_0900_as_ci` on MySQL 8+ and `utf8mb4_uca1400_nopad_as_ci` on MariaDB 10.10+; older servers keep `utf8mb4_general_ci`. Existing ones keep `utf8mb4_general_ci` until altered; to switch, `ALTER TABLE t MODIFY col VARCHAR(n) COLLATE <collation>` (check `unique` columns for rows that now differ).

### SQLite: a RunSQL beside a rebuild is no longer refused

Such a migration commits in steps, so a failure can return `MigrateError::PartiallyApplied`, as on MySQL. Migrations without that mix still run in one transaction.

### A panicking `on_commit` callback no longer escapes `atomic`

It is logged and the later callbacks run. Code that caught that panic around `atomic` should watch the `rustango::error` log instead.

### Inbound `X-Request-Id` needs a trusted proxy

`RequestIdLayer::default()` keeps a client's `X-Request-Id` only when the request came through a proxy named in `with_trusted_proxies` (`RealIpLayer::trust_proxies`). Elsewhere each request gets a fresh id; list your ingress or calling services there to keep cross-service ids.

### SQLite: a UUID key stored twice is a 404

ViewSets and template views refuse a UUID that matches one row as BLOB and another as TEXT (404, or skipped in a bulk action). Remove the duplicate row to reach it.

## 0.60.10

### New `TenantScope` extractor

A Postgres `Tenant` still holds a registry connection for the whole request. Handlers that only use `t.pool()` can take `TenantScope` instead and hold none.

### `InMemoryJobQueue` dispatch inside `atomic`

The job runs after the commit and never on rollback. `pending_count()` counts it only from the commit.

### Dead letters carry the current payload shape

`JobDeadLetter::payload` is the payload decoded and re-encoded as the job type; one that does not decode is passed as stored.

### MySQL: oversized keys fail at render

A migration whose pk, unique column or index exceeds 3072 bytes (utf8mb4 counts 4 per `max_length` char) now errors before any statement runs; it failed with `ERROR 1071` before. Shorten the `max_length`. Widening a column inside an existing index is checked too, and a key on unbounded text, binary or JSON (`ERROR 1170`) is refused.

### New projects: dev server on loopback

Only new scaffolds change. To match in an existing project, drop `RUSTANGO_BIND` from `.env`, add `RUSTANGO_BIND: 0.0.0.0:8080` under the compose `rust` service's `environment:`, and publish `"127.0.0.1:8080:8080"`.

### `make:*` verbs check features

`make:viewset` and `make:test` need `admin` (`make:viewset --tenant` needs `tenancy` instead), `make:serializer` needs `serializer`, `make:form` `forms`, `make:job` / `make:worker` `jobs`, `make:scheduled` `scheduler`, `make:notification` `notifications`. Without it the verb now errors instead of writing a file that does not compile.

### `Cli::with_csrf` cookie follows `secure_cookies`

With `[security] secure_cookies = false`, or on a non-prod tier with it unset, the CSRF cookie is no longer `Secure`. A `Cli` without `with_settings_from_env` is `Secure` only when `RUSTANGO_ENV` is `prod`, so an HTTPS staging host loses the flag; load settings or use `with_csrf_config` to force it.

### New fullstack projects: a bad config stops boot

`main.rs` loads settings once and passes them to `admin_router(pool, &settings)`; a config that fails to load stops `Cli::run` instead of dropping `[admin]` table restrictions (a missing `config/` only warns). Existing projects are unchanged.

### `Settings::load` inside `with_overridden` returns the overlay

A test that loaded `config/` inside the scope now gets the overlay instead. `Settings::load_from(dir, _)` still reads the files.

### Unknown settings keys warn

Loading settings prints one stderr line per key nothing reads. Fix or remove those keys; `RUSTANGO_CONFIG_STRICT=1` refuses them.

### CSRF answers an oversized form with 413

A form-encoded POST over the body limit now gets axum's 413 from `CsrfLayer` instead of a 403. Without a `BodyLimitLayer` the CSRF read follows the app's `DefaultBodyLimit` (2 MiB unless set; still 2 MiB under `DefaultBodyLimit::disable()`).

### `embed_migrations!` on a missing directory warns

The build still succeeds, with a `deprecated` warning; `-D warnings` builds fail. Create the directory or fix the path. Add a `build.rs` with `println!("cargo:rerun-if-changed=migrations");` so new files are embedded without a clean build.

### Fewer `m2m_changed` signals

`set` with the current set and `clear` on an empty relation no longer send `m2m_changed`. A receiver that counted them will see fewer calls.

### Bound attributes must match the field type

`#[serializer(max_length / min_length)]` and `#[form(...)]` length bounds need a string field; `min` / `max` need a numeric one. A mismatch, which never had an effect, no longer compiles: drop the attribute.

### `ModelFormFor::from_json` refuses unknown keys

A JSON key that names no model field is now a per-key `FormErrors` entry. `parse` (form-encoded) still ignores such keys.

### `dispatch` inside `atomic` is transactional

`DatabaseJobQueue::dispatch` inside an `atomic` block on the queue's pool now commits or rolls back with the block. Code that relied on the job surviving a rollback must dispatch outside the block. Holding the block's `TxGuard` across `dispatch` makes it fail with a `NestedAtomic` queue error.

### Undecodable job payloads retry

A payload that fails to decode is `Retryable` (spends attempts, then dead-letters) instead of dead-lettering at once.

### Admin `add` hooks also see the new row

After a create, the written row (parent or inline child) must be inside `register_admin_queryset!` and pass the `add` hook, now called again with `Some(&row)`; a hook that refuses every `Some` now refuses every create. After an edit, the written row is checked against the queryset scope only; the `change` hook still sees only the row before the edit. A refusal returns 403 and rolls back the whole edit.

### `PageKey` takes the full path

Under `Router::nest`, pass `CachePageLayer::invalidate` the path with the nest prefix (`/en/about`, not `/about`). Old entries expire on their timeout.

### `RedisCache` calls time out

A command now fails after 2 s and a connect attempt after 5 s. Build with `RedisCache::with_timeouts` if a slow link needs more.

### Schema-tenant purge refuses a schema other schemas depend on

The error lists each outside object and what it uses; drop or move them, then purge again. An extension only the tenant uses is dropped with its schema.

### Vector and geometry columns get one `makemigrations` step

Snapshots now carry the dimension / SRID, so on PostgreSQL the first `makemigrations` emits an `AlterColumnType` for each sized `vector` or `geometry` column, which rewrites the table under an exclusive lock: plan it for large tables. MySQL and SQLite get nothing (both stay `TEXT`). The cast fails on rows with another dimension, or with an SRID other than 0 or the model's; SRID-0 rows take the model's SRID.

### Template views merge processors and `ExtraContext` everywhere

All class-based views now add the registered context processors' keys, and every view (not only `ListView`) merges `ExtraContext`. A template that relied on such a key being undefined sees a value now.

### Media refuses dead collections

`move_to_collection`, `save_bytes` and `begin_upload` now return `MediaError::Other("collection N is missing or deleted")` where they used to succeed.

### Number and currency output changed for some locales

`format_number` / `format_currency` now emit U+00A0 / U+202F instead of ASCII spaces, and move `€` for de, nl and most European locales. Code or tests that compare these strings need the new forms.

### Translation lookup order

A base-language override (`pt`) no longer hides a region file entry (`pt-BR`), and a flat entry in an earlier locale of the chain now beats a plural entry in a later one.

### New `SqlError::ValueNotSupportedInDialect`

Raw SQL helpers return it for a Postgres-only bind on MySQL/SQLite, or a `SqlValue::List` bind on any backend, where they used to panic. `SqlError` is `#[non_exhaustive]`, so matches keep compiling.

### Deletes clear generic M2M junction rows

Deleting a model that declares `generic_m2m(...)` now also deletes its junction rows; so does `Model::truncate`. On MySQL and SQLite this runs as two statements in one transaction.

## 0.60.9

### Idle connections close after 75 s

The built-in server closes a new connection that sends no complete request head in 30 s (`RUSTANGO_HEADER_READ_TIMEOUT_SECS`), and an idle keep-alive connection after 75 s (`RUSTANGO_KEEP_ALIVE_TIMEOUT_SECS`). Keep the keep-alive limit above your proxy's idle timeout. It serves HTTP/1 only unless the new `http2` feature is on.

### `HttpError::Reqwest` text has no URL

`HttpClient` errors no longer include the request URL, which can hold a token. Log the target yourself if you need it.

### CSRF skips the token for browser report bodies

A POST with `Content-Type: application/csp-report` or `application/reports+json` passes `CsrfLayer` without a token only at a path in the new `CsrfConfig::report_paths` (default `["/__csp-report"]`), with a same-origin or no Origin. Mount `csp_report_router` elsewhere? Add the path with `CsrfConfig::report_path`. A `CsrfConfig { .. }` literal without `..Default::default()` needs the new field.

### `BodyLimitLayer` sets the extractor limit

On POST, PUT, PATCH and QUERY its `max_bytes` is now the only body cap; axum's 2 MiB default no longer applies there. A `DefaultBodyLimit` layered outside it still applies; a route that wants less can also add its own inside.

### `TestClient::login` sends a GET first

With no CSRF cookie in the jar it GETs the login path before posting. A test that counted requests or wanted the 403 sees one more request and the real login result.

### `loaddata` omits missing fixture keys

A key absent from a fixture entry now takes the column default instead of NULL. Write `"field": null` to store NULL.

### MySQL JSON key checks are literal

`has_key("a.b")` now looks for the key `a.b`, as on PostgreSQL, not for `b` under `a`; `*` no longer matches any key.

### MySQL / SQLite JSON paths are quoted

`json_path` emits `'$."a"."b"'` instead of `'$.a.b'`. Rows are the same; only tests that match the SQL text need updating.

### `dumpdata` leaves out missing unmanaged tables

An unmanaged model whose table does not exist yet is skipped instead of failing the dump, even when named with `--model`.

### `auto_now` fields change in memory on save

After `save` / `save_pool` / `save_on` / `save_tx` the `auto_now` field holds the stored timestamp, not the value it had before. `upsert` / `upsert_on` now do the same, and no longer write a hand-set `auto_now` value.

### `inspectdb` output changes

On MySQL a plain `tinyint` is now `i16` (only `tinyint(1)` is `bool`) and `int unsigned` is `i64`. A column that is not a lower-case identifier becomes a lower-case field with `column = ".."`. Re-run it rather than diffing old output. A repeated field name gets a `_2` suffix, and a `model` / `auto` table a `_`.

### Admin detail page shows fewer rows

Inline panels stop at 100 rows and the audit trail at 20 entries; a custom `detail.html` / `_inline_panels.html` can show `panel.more_rows_filter` as the link to the rest.

### Admin signals fire for inline child rows

`admin_pre_save` / `admin_post_save` / `admin_pre_delete` / `admin_post_delete` receivers now also see the child tables of inline rows; filter on `ctx.table` if a receiver assumed only top-level models.

### Refused deletes are 409, refused CBV writes 422

ViewSet `destroy`, `DeleteView` and `delete_selected` answer an FK refusal with 409 (was 500, or 400 for `delete_selected`). `CreateView` / `UpdateView` answer FK / NOT NULL / CHECK refusals with the form and 422 (was 500).

### Admin edit keeps untouched lossy fields

A PG array/range/hstore/vector/geometry field, an empty-looking JSON field or an out-of-`choices` value that the form sends back as shown is left out of the UPDATE. Dynamic JSON rows now hold PG array/range/hstore/vector/point values where they held `null`.

### `migrate --dry-run` prints more

A fresh project's dry-run now lists the framework's system tables and the bootstrap tables, under `-- … (system, …)` and `-- bootstrap <table> (idempotent)` headers. Scripts that took "nothing to migrate" for granted on a new database will see SQL instead.

### `dumpdata` writes rows in pk order

Entries of each model now come sorted by pk; the JSON is otherwise unchanged.

### Tenancy `dumpdata` / `loaddata` are scoped

In a tenancy project they cover registry models only; pass `--tenant <slug>` for a tenant's models. A fixture entry for a model of the other scope is refused, not written to the registry. A PG schema-mode tenant missing one of the tables refuses the whole verb; migrate it first.

### M2M junction DDL follows the target pk

New auto-created junctions to a text or UUID pk get that column type, and every junction FK names the real pk column. Snapshots are unchanged, so existing junctions get no new migration.

On MySQL, an auto-created junction whose two pk columns exceed 3072 bytes (4 per VARCHAR char) is refused when the migration renders; shorten the string pks' `max_length`.

### SQLite JSON-path equality with null or an object

`json_path(..) = Json(null)` now matches stored JSON nulls, and object literals match whatever their key order. Such filters return more rows on SQLite than before; they no longer use an index on `json_extract`.

### Session state on a `PoolConn` reaches the next borrower

Nothing resets it on release. If you `SET` anything on a held connection, call `conn.close_on_drop()` before dropping it.

### PG FATAL errors end an `atomic` block

After a FATAL/PANIC error (terminated backend, `idle_in_transaction_session_timeout`) later statements in the block return `ExecError::AtomicAborted`, not a driver I/O error.

### More `_on` methods work on every backend

`fetch_paginated_on`, `in_bulk_on`, `annotate_count_children_on`, `explain_on`, `QuerySet::delete_on`, `UpdateBuilder::execute_on`, `ForeignKey::get_on` and `fetch_aggregate_on` take a `SqlExecutor`; Postgres executors still work. With more than one backend feature on, `fetch_paginated_on` and `annotate_count_children_on` need the model's MySQL/SQLite `FromRow` (`#[derive(Model)]` has it). These, `explain_pool`, `delete_on` and `execute_on` now count in `assert_num_queries`. `select_rows_on` and the free `insert_on` / `update_on` stay Postgres-only. This corrects the 0.60.8 note that the other `_on` methods stay Postgres-only.

### MySQL `dbshell` refuses unknown URL options

`manage dbshell` now fails on a MySQL `DATABASE_URL` option it cannot pass to the `mysql` client (anything but the sqlx ones); it used to drop them all, `ssl-mode` included.

### Tenant-user deactivation in the admin signs out

A user deactivated in the admin must sign in again after reactivation; old cookies and refresh tokens no longer come back.

## 0.60.8

### Pools no longer ping before every checkout

`test_before_acquire` is now off, tenant pools included; only a connection idle 30 s or more (`RUSTANGO_DB_IDLE_PING_SECS`) is pinged before checkout. Set `pool_test_before_acquire = true` or `RUSTANGO_DB_TEST_BEFORE_ACQUIRE=true` to ping every checkout. `PoolTuning` gains `test_before_acquire` and `idle_ping_after`, `DatabaseSettings` gains `pool_test_before_acquire` and `pool_idle_ping_secs`, so struct literals need them or `..Default::default()`.

### Page-cache entries change format

`CachePageLayer` writes a binary frame through the new `Cache::set_bytes`; entries in the old JSON format are a miss and get overwritten, so the first request per page after the deploy recomputes (during a rolling deploy, old and new replicas each see the other's entries as misses). `get` on a key written with `set_bytes` is an error when the bytes are not UTF-8. A custom `Cache` backend keeps compiling (the new methods have base64 defaults); override them to store raw bytes.

### `fetch_on` / `count_on` reads work on every backend

Other `_on` methods stay Postgres-only. `fetch_on`, `count_on` and the `values` / `aggregate` `fetch_on` now take a `SqlExecutor`; any Postgres sqlx executor still works. With more than one backend feature on, `fetch_on`, `ForeignKey::get_on`, `in_bulk_on` and `fetch_with_prefetch` need the model's MySQL/SQLite `FromRow`, which `#[derive(Model)]` provides.

### Admin treats credential columns as secret

Columns named `password_hash`, `password` or `database_url` now behave like a `password` widget in the admin: shown only as set/unset, rendered empty on edit (empty keeps the stored value), and not searchable or filterable.

### Operator console sessions are shorter

Console sessions now end after 30 minutes idle or 12 hours after sign-in (`tenancy::session::SESSION_TTL_SECS` was 7 days). `session::decode` refuses a cookie older than that cap whatever its `exp`, so cookies issued before the upgrade more than 12 hours ago need a fresh sign-in.

### Operator deactivation signs out; self-reset moved

Deactivating an operator (console, CLI or registry admin) now ends their sessions for good; after reactivation they sign in again. The console's reset-password form no longer works on your own account; use change-password.

### The JWT claims hook runs on refresh too

`Config::extra_claims` is now called on `/refresh` as well as `/login`, with the user's current row. A hook with side effects runs once per refresh.

### CSRF exempt prefixes match by segment

`CsrfConfig::exempt_prefix("/beacon")` no longer exempts `/beacon-admin`. A prefix meant to cover sibling paths must list each one.

### MySQL upsert checks its target

On MySQL, `ConflictClause::DoUpdate` / `bulk_upsert_pool` now return `SqlError::ConflictNotSupportedInDialect` when the model has another unique key (PK, `unique`, unique index) without an `Auto` column. Upsert on that key, or split the write.

### `Dialect::write_conflict_clause` takes the insert's columns

A custom `Dialect` adds a `caller_set: &[&str]` argument after `model`: the bound columns minus `InsertQuery::generated`. On MySQL, a `DoUpdate` insert whose caller set an `Auto` PK (a `default_uuid_v7` one too) counts the PK as a key that can clash, so a target other than the PK is refused. A hand-built query with a fresh id marks it with `.generated(vec!["id"])`.

### Self-table subqueries are aliased

A subquery over the same table as its outer query now reads `FROM "t" AS "__rustango_self"`. Raw SQL snapshots of such queries change; results of self `where_has` / `annotate_*` are now correct.

### `assert_num_queries` counts values and aggregate reads

`values()`, `pluck`, `value`, `pluck_pairs` and `aggregate()` reads now count one each. Raise the expected count in tests that run them inside the block.

### `dbshell` hands `psql` the URL

`psql` now runs as `psql --dbname <url>` with the password in `PGPASSWORD`, so libpq reads every URL option; an option libpq does not know (a sqlx-only one) now fails the shell. `command_for` is unchanged.

`dbshell`, `db:dump`, `db:restore` and `migrate-tenant-storage` refuse a Postgres URL with a raw `@` after a `?` or `#`: it could be the password or a query value. Percent-encode it (`%40`, `%3F`, `%23`).

### CLI verbs that used to pass now fail

`prewarm-pools` and `audit-cleanup` exit non-zero when any tenant fails; `check` with any argument but `--deploy`, and `dumpdata --model` / `--exclude` with a name no model has, are errors.

### `dumpdata` fixtures carry M2M links

Rows of a model with an auto-created M2M relation get a `"<relation>": [pk, ...]` field. Older fixtures still load; a tool that reads fixtures should ignore the new keys.

### `showmigrations` and `migrate --dry-run` output

Both also list the framework's system chain, and `--dry-run` labels its steps `(system, …)`. A file replaced by an applied squash shows `[X] … (replaced by a squash)`. Tenancy `showmigrations` shows tenant-scoped files as `[X]` / `[~]` / `[ ]` with a `(k/n tenants)` count.

The framework's tenant steps now show the same `(d/n tenants)` count. With zero tenants a tenant-scoped file prints `[-] name (no tenants)`; scripts that parse the output need both forms.

### Fullstack admin session key

Projects generated with `--template fullstack` signed admin cookies with a new random key per process. Copy the new `admin_router` from `docs/getting-started.md`; on `RUSTANGO_ENV=prod` it refuses to start without `RUSTANGO_SESSION_SECRET`.

## 0.60.7

### API keys are keyed by the session secret (#2617)

New and used API keys are HMACs under `RUSTANGO_SESSION_SECRET` (dev: `./var/.rustango_tenant_session.key`); rotating it invalidates them, and prod needs it set. Use `set_api_key_secret` for a separate key.

### CLI passwords are validated (#2589)

The `manage` password verbs now refuse a password the forms refuse (under 8 characters). Scripts that set short passwords add `--skip-validation`; prefer `RUSTANGO_PASSWORD` or `--password-stdin` over `--password`.

### Login attempts are reserved up front (#2378)

Every login reserves its account-lock slot before the password check; HTTP Basic and API-key checks also hold a per-IP and per-tenant-scope token while they verify. When a limit is full only with checks still in flight, the next one waits (up to `hash_wait`, then `503`) instead of getting `429`. Only failures lock an account, and a locked account is refused before the user lookup, cached Basic credentials included.

### `values()` cell types follow the column type (#2655, #2486)

`values()`, `values_list()`, `annotate()` and their `fetch_on` read SMALLINT as `I16`, INT as `I32` and REAL/FLOAT as `F32` on every backend; MySQL and SQLite used to give `I64` / `F64`. SQLite model dates, times and decimals read as `DateTime` / `Date` / `Time` / `Decimal`, not `String` / `F64`. PG `fetch_aggregate_on` now reads NUMERIC, UUID, dates and times as well. Match the narrower variants too, or widen with `i64::from`.

## 0.60.6

### Strict Bool and null decoding (#2530)

`parse_form_value` now rejects a Bool other than `true/false/1/0/on/off/yes/no` (any case) or empty; it used to read it as `true`. A ViewSet without a serializer answers `400` to JSON `null` on a NOT NULL field, and stores a JSON string sent to a Json field as a JSON string.

### Column defaults on create (#2528)

A ViewSet or `ModelForm` create that omits a non-PK field with `#[rustango(default = …)]` now stores the default, not `false`/`NULL` or a `400`, and the OpenAPI create body no longer lists it as `required`. A Bool follows its default only in a JSON body; in a form-encoded body or a `ModelForm` an absent Bool is still `false`.
The value is the database's: a SQLite `CURRENT_TIMESTAMP` default uses SQLite's clock and `YYYY-MM-DD HH:MM:SS` format, so use `auto_now_add` for timestamps.

### `auto_now` on REST and form updates (#2527)

ViewSet PUT/PATCH, template `UpdateView`, `ModelForm` updates and `ModelFormFor::into_update_query` now set `auto_now` columns to the current time, as the admin did.

### ViewSet field-rule errors (#2529)

A write breaking `choices`, `max_length`, `min`/`max` or a named validator was a `500`; it is now a `422 validation_failed` with `details` keyed by field, the same shape as serializer errors. Template views show the shorter messages for `choices` and validators too.

### Unmanaged models keep their tables

`makemigrations` no longer drops the table of a model you set to `managed = false` or `view` (#2576). To drop it, delete the model, or write a `DropTable` in an `--empty` migration.

### Branched migration chains and `Migration::merges`

`makemigrations` now refuses a chain with two leaves from one parent history; run `makemigrations --merge` first (#2574). `Migration` has a new `merges: Vec<String>` field (add `merges: Vec::new()` to struct literals), and `make_merge_migration_from` is gone: call `make_merge_migration(dir)`.

### Keyed `String` fields need `max_length`

A primary-key, `unique`, indexed or foreign-key `String` (field or container index) without `max_length` no longer compiles (#2575): MySQL cannot index its LONGTEXT. Add `max_length = N`; on PG and SQLite the next `makemigrations` emits the type change.

### Purge deletes media objects

Set `TenantPoolsConfig::media_storage` (for example via `Cli::with_tenant_pools`) to the registry your `MediaManager` uses; a purge then deletes the tenant's media objects, otherwise it lists the `(disk, key)` of each one it left (#2569). On MySQL and SQLite it deletes only when no other tenant and not the registry use the tenant's database. `TenantPoolsConfig` gains a field, so its struct literals need `..Default::default()`; `decommission::Report` is now `#[non_exhaustive]`.

### SSO sign-ins send auth signals

SSO logins and refusals now reach `user_logged_in` / `user_login_failed` receivers, as sources `admin_sso`, `tenant_admin_sso` and `member_sso` (#2559). A receiver that matched `source == "admin"` for the admin SSO code step must now match `admin_sso`. A refusal names the IdP's email only when verified, else its subject.

### Member SSO no longer provisions users by default

`MemberAuthConfig::default().auto_provision` is now `false`: an unknown verified email is refused (#2560). Set `auto_provision: true` to keep creating members on first sign-in.

### Scoped MCP user keys stay scoped

The framework now reads `Agent.data["scoped"]`: set at creation, on any grant or revoke, and on the next resolve of a key with grants. Such a key with no grants left resolves to no tools instead of the owner's full set (#2537). `data` is read-only in the agent admin. An old scoped key whose grants were all removed before upgrading still counts as unscoped; revoke and reissue it.

### HMAC auth on a tenant-resolved app (#2492)

The tenant header and port are still unsigned by default. Add `.bind_tenants(..)` to tie keys to their tenant; `.signed_headers(["x-org"])` and `.sign_port()` sign more, and clients then sign with `RequestToSign::header` / `port`.

### `ViewSetPerms` is all-of (#2522)

A user now needs every codename listed for an action, not any one. A list meant as alternatives needs a role that grants them together.

### Admin superuser-only fields (#2520, #2521)

`user_id` on `rustango_api_keys` and `rustango_agents` is now read-only on edit for non-superusers.
On `rustango_users` and `rustango_admin_users`, `is_superuser` and `email` are read-only for them on add and edit, `password_hash` on edit, and superuser rows refuse their edits and deletes.
An admin built with `with_user_perms` treats the user as a non-superuser even with a superuser session. An admin with no login now lets anyone edit SSO links and providers, as it does every other table.

### Set operations on `update()` / `delete()` (#2452)

A queryset with `union`, `intersection` or `difference` now fails `update()` and `delete()` with `QueryError::SetOperationDml`, bounded or not. Match that instead of `BoundedDmlReason::SetOperation`, which is deprecated and never returned. Filter the rows with `where_in_subquery` / `where_not_in_subquery` instead.

### `post.author` after a relation filter (#2412)

A typed fetch filtered or ordered through `author__x` no longer loads `author`; reading it is one more query. Add `select_related("author")` where the code reads it. `values_dict` / `values_list` / `values_list_flat` ignore `select_related`. A hand-built `SelectQuery` with joins must set the new `select_related` field to their aliases, or the related rows stay unloaded.

### `filter(field, None)` (#2413)

`filter("parent", None)`, `Q::eq("parent", None)` and any `=` against NULL now return the rows where `parent` is NULL, and `exclude` the rest; they used to return no rows. `<>` against NULL means `IS NOT NULL`. Code that relied on a `None` id matching nothing must check for `None` first.

## 0.60.5

### Passkeys in `public` on schema-mode tenants

`migrate-tenants` now creates `rustango_webauthn_credentials` in each tenant schema, which hides `public.rustango_webauthn_credentials`; passkeys stored there stop working (#2518). Rows are not copied, since user ids overlap across tenants. Before upgrading, move each tenant's rows by hand, e.g. `INSERT INTO "<schema>".rustango_webauthn_credentials SELECT * FROM public.rustango_webauthn_credentials WHERE user_id IN (<that tenant's user ids>)`, then delete them from `public`. `migrate-tenants` warns, naming the tenant, when it adds the table to a tenant that already had users while `public` holds rows.

### Impersonation links use https by default

Unset `RUSTANGO_TENANT_SCHEME` now means https when cookies are `Secure` (prod tier, or `[security] secure_cookies`), except on loopback hosts (#2425). A plain-http deploy on a real host must set `RUSTANGO_TENANT_SCHEME=http`.

### Password changes refuse a stale row

A password change or reset whose user changed password meanwhile now fails with "changed meanwhile; try again" instead of overwriting it (#2467).

### Auth links take a `LinkScope`

`PasswordReset`, `EmailVerification` and `MagicLink` `issue`/`verify`/`verify_single_use` take a `&LinkScope` as their first argument, and every `confirm_password_reset_*` takes a `LinkTarget` in place of the pool (#2472). In a tenant app pass the request's `&Tenant` to both (`LinkScope::from(&t)`, and `&t` to confirm); `LinkScope::audience` / `LinkTarget::audience(&pool, ..)` are for single-database apps. A link for another scope fails with the new `AuthFlowError::WrongScope`, and `AuthFlowError` is now `#[non_exhaustive]`: add a `_` arm to exhaustive matches. Links issued before the upgrade are refused.

### Workers from `make:worker` (#2331)

The template's reclaim after `shutdown` never ran for a killed worker. In a worker you generated, drop that line and add `.reclaim_stuck_after(Duration::from_secs(300))` to the queue builder.
`ensure_table` adds a `rustango_jobs_locked_idx` index at the next boot.

### Tenant database URLs (#2320)

Creating or editing a tenant now refuses a `postgres://`, `mysql://`, `mariadb://` or `sqlite:` URL that sqlx cannot parse. Secret references are not resolved there, so they pass unchecked.

### Scoped pools quote the schema (#2325)

Before, a legacy mixed-case schema such as `Acme` got `search_path` `acme`. Writes through `scoped_pool` may have landed in `acme` or `public`; check those for its rows.

### `SearchClause` with no columns

A `SearchClause` with a non-empty query and no columns now matches no rows (`WHERE 1 = 0`); it used to be dropped. A ViewSet without `search_fields` still ignores `?search=` (#2391).

### Admin: inline delete of a `soft_delete` child

Ticking DELETE on an inline row of a `soft_delete` model now stamps its column, as the main delete does; it used to remove the row (#2453).

### Admin: audit in the write's transaction

An inline row of an `audit(...)` child model now writes its audit row in the edit's transaction; if that write fails, the edit is not saved (#2389).

The same holds for admin delete, soft delete, `delete_selected` and `restore_selected` on an `audit(...)` model: a missing or failing audit table now refuses the delete (a 500 or the missing-table page) where it used to delete and log a warning (#2390).

### `migrate-tenant-storage` takes the tenant offline

The tenant is inactive for the whole move, plus a `--drain-secs` wait before the dump (default 30 s, the tenant cache TTL); `active` comes back on success, failure or Ctrl-C; if the process dies, run `edit-tenant <slug> --activate`. A suspension made during the move is undone when it ends; suspend again afterwards. Stop workers that write to the tenant without the resolver first (#2383). Drop the old copy by hand, never with `purge-tenant` (#2382).

### Admin: passkeys and registry tables

No admin serves `rustango_webauthn_credentials` any more; with `passkey`, `migrate` creates it on the single database or on each tenant, never the registry (#2364). With `tenancy` compiled in, a plain `admin::Builder` hides `Org`, `Operator` and the other registry-only tables; an admin you mount on a tenancy registry needs `.registry_mode()` to list them, and lists only registry tables (#2365).

### SSO: missing provider table

A missing `rustango_sso_providers` table now reads as no providers, so bare-admin `resolve_by_slug` returns `Ok(None)` instead of an error (#2366).

### Migrations re-add some FKs

On MySQL, dropping the index a composite FK uses now drops and re-adds that FK (#2326). On PG and MySQL, renaming an FK or M2M junction column re-adds its FK under the new column's name, which re-checks every row (#2307). FKs on columns renamed by 0.60.4 or older keep their old names: `migrate` finds them by column, but `sqlmigrate` prints the new name.

### `create_tenant` fails on a failed migration

`api::create_tenant` (and `create_tenant_if_missing`) now returns `Err` when the tenant's migrations fail, and leaves the tenant inactive. It no longer migrates the other tenants. The next `create_tenant_if_missing` for that slug migrates and activates it; a tenant you suspended stays inactive (#2392).

### `forget-pending` reads every tenant ledger

In a tenancy project `forget-pending` now refuses a migration any tenant applied, inactive ones included, and fails if a tenant's ledger can't be read, such as a missing SQLite file (#2393).

### Schema-mode tenants need a new schema

Creating a schema-mode tenant now fails if its schema already exists. Drop it or pick another `--schema-name` (#2394).

### `create-api-key --expires-days` must be positive

`--expires-days 0` or below, and values past chrono's range, are now refused (#2395).

## 0.60.4

### Tenant admin: TOTP and translations

Run `migrate` once: it creates `rustango_translations` on the single database or the registry; a tenancy registry also gets `rustango_audit_log` and, with `totp`, `rustango_admin_totp`. `Translation` is now `scope = "registry"`: edit translations from a non-tenant admin, as a tenant admin no longer serves the editor or `export.json`. No admin lists `rustango_admin_totp` any more (#2360).

### `check --deploy`: SSO providers that refuse every user

New `[sso]` warnings name providers with no `SsoLink` rows that can't sign in any existing user (#2359). In a tenancy project `check --deploy` now opens every active tenant's pool to look, 8 at a time.

### Admin write errors

A bad inline row now refuses the edit and rolls back the parent UPDATE and all inline writes; the edit's `post_save` fires after that commit (#2339). Deleting a referenced row returns 409, after `pre_delete` signals but with no `post_delete` (#2340). Form errors no longer carry driver text (#2345); an unknown action is a 400 (#2346). `InlineApplyOutcome::failed` is deprecated: it is always 0.

### Scheduled jobs under a lock: use `once_per_period`

`with_lock` inside `Scheduler::every` still runs once per pod per period. Tick often and wrap the body: `scheduler.every(name, Duration::from_secs(60), …)` calling `lock.once_per_period(name, day, body)` (#2330).

### Job retries

`EmailJob` now makes 8 runs with 5s doubling backoff, about ten minutes (#2332). `MAX_ATTEMPTS = 0` now means one run (#2333). Per-queue mailers hold for in-memory queues only; with database queues use one mailer per jobs table (#2334, #2338).

### Admin audit feed: hook-scoped tables are superuser-only

Under `with_user_perms`, `/__audit` and the home "recent actions" skip tables with a queryset or `view` hook (#2342).

### `MediaPerms`: upload attribution and collection checks

`POST /uploads/begin` now answers 403 when `uploaded_by_id` is not the caller's id (superusers exempt), and a `collection_id` also needs `rustango_media_collections.view` (#2343). The same view is needed to move media into a collection and to create one under a `parent_id`. `required_codenames` returns the extra codename too, so policies built on it change the same way.

Custom `MediaAuthorizer`s: `POST /media/{id}/move` now arrives as `Change(MediaMove { id, collection_id, .. })`, not `Change(Media(id))`; a policy ending in `_ => false` refuses moves until it gets an arm. `NewCollection` carries `parent_id`.

### `values()` returns `Bool` and `Json` on MySQL and SQLite

A bool column used to come back as `SqlValue::I64`, a JSON column as `Null` (MySQL) or `String` (SQLite). Code matching `I64` / `String` for these columns must match `Bool` / `Json` now, as on Postgres. Aggregate aliases keep their own type (#2296).

### `db:restore --clean` needs `--yes`

Scripts must pass `--clean --yes`; without it the command asks on a terminal and errors otherwise. `--clean` takes only a non-empty regular file, and a tenancy project refuses it. Restores now run in one transaction, so a dump with its own `BEGIN`/`COMMIT` or non-transactional statements may need editing (#2283).

### `flush` on Postgres no longer cascades

If a table outside the filter references a flushed one, the flush now fails and clears nothing; add that model with `--model` or `--app` (#2285). An `ON DELETE CASCADE` link from such a table still empties it on MySQL and SQLite, but Postgres refuses.

### Tenancy `flush` needs `--tenant <slug>`

In a tenancy project plain `flush` now errors; use `flush --tenant <slug> --yes`. It clears only that tenant's tables; the registry is never flushed (#2284).

### Tenant PG pools set `application_name`

Database-mode tenant pools connect as `rustango-tenant:<org id>`, overriding one in the URL. A purge ends those sessions; any other session open on the database makes it fail (#2291).

### Tenant schemas are no longer shared

`create-tenant`, the console, the webhook and `migrate-tenant-storage` refuse a schema another tenant uses (#2290). Rows that already share one are not touched; `purge-tenant` now refuses to drop a shared schema, or one with a name provisioning would refuse (e.g. `public`, uppercase). Drop those by hand.

### A provisioning retry only resumes a never-activated tenant

Activating an org, editing an active one, or deactivating it drops its link to failed provision runs. A half-provisioned tenant activated by hand can no longer be resumed; a replay fails as "slug already exists" (#2292).

## 0.60.3

### `makemigrations` renames an M2M junction's column

Changing `src_col` / `dst_col` with the same `through` and tables now writes `RenameColumn` ops, so the rows stay. It was Drop + Create (#2245).

### Colliding FK names are refused

Two FKs whose `<table>_<column>_fkey` cuts to the same 63 bytes now fail at render, before the op that adds them, on PG and MySQL; rename a table or column. On MySQL, earlier ops of that migration have already committed (#2245).

A self-referencing M2M whose two columns both change is refused by `makemigrations`; rename one per migration.

### Custom `Cache` backends: override `touch`

`SessionStore::touch` now calls `Cache::touch`. The trait default is a get then a set, which can revive a session deleted in between; override it to extend only a live key (#2300).

### `[mcp] rate_limit_per_minute = 0` means unlimited

It used to refuse every request with 429 (#2299).

### i18n locale matching

`languages = ["pt-BR"]` now loads `pt_BR.json` (#2288), and `negotiate_language` picks `en` over `en-GB` for `en-US` (#2289). Check any test that pinned the old pick.

### `IpFilterLayer::behind_trusted_proxy` (opt-in)

The filter still checks the socket peer by default. Call `.behind_trusted_proxy()` to gate the client a `RealIpLayer::trust_proxies` layer resolved; then list client networks, not proxy ones (#2278).

### Purge pages with `CachePageLayer::invalidate`

Replace hand-built page-cache keys with `layer.invalidate([&PageKey::new(path, host).tenant(slug)])`; since 0.60 they miss the tenant and delete nothing (#2252).

### `RUSTANGO__LOGGING__FORMAT` now applies under `#[rustango::main]`

If it is set in the env or `./.env`, the default subscriber uses that format; before, it was ignored there (#2258).

### `Cli` behind a reverse proxy

Call `Cli::with_trusted_proxies(["127.0.0.1/32"])?` so logs and login limits key on the client, not the proxy (#2255).

### Mistyped env overrides now warn

A var with one `_` after `RUSTANGO` and `__` later is ignored, as before, but config loading now prints a warning. Rename it to `RUSTANGO__SECTION__KEY` (#2257).

### MCP 401 body is JSON

A missing or invalid agent token now gets a JSON-RPC error (code `-32001`), not plain text. Status and `WWW-Authenticate` are the same (#2259).

### Webhook headers are checked

`WebhookSubscription::header` with an invalid name or value makes `dispatch` return `JobError::Fatal` (#2236).

### MCP SSE streams close

The stream ends at the JWT's `exp` and within a minute of a revoke; clients should reconnect with a fresh token (#2237).

### `CachePageLayer` skips responses whose `Vary` is not in the key

Behind compression or `LocaleMiddleware`, pages stop being cached until you add the header, e.g. `.vary_on(["accept-encoding", "accept-language"])` (#2219).

### `S3Storage` default timeouts

10 s to connect; GET, HEAD and DELETE fail after 60 s without a reply or body chunk; an upload gets 60 s + size / 256 KiB/s. A client passed to `with_http` replaces all of them (#2220).

### `m2m_changed` skips no-op `add` / `remove`

A receiver that counted on a signal for a duplicate `add` or a missing `remove` no longer gets one (#2221).

### Password-reset links from before the upgrade are refused

`confirm_password_reset_pool` / `_single_use` need the issue time new links carry, and return `Expired` for older ones and for a link older than the last password change (#2248). Users request a new link. The `_into` forms are unchanged.

### Admin SSO with a TOTP device shows a code step

The callback now renders a code form posting to `{admin}/login/sso-totp` before the session is minted (#2249). With `totp` on, SSO also fails closed when the device table cannot be read.

### Member logout on a path-prefix tenant

Use `member_auth::logout_at(pool, &user, &org, full_request_path)`; `logout` clears `Path=/`, which leaves a prefix tenant's cookie in the browser (#2251).

### `Dialect::write_ilike_typed`

New provided method; the writers call it with the column's field type. A custom dialect that needs a cast before `ILIKE` overrides it (#2229).

### `Dialect::quote_literal`

New provided method for inline string literals. On MySQL a `\` in a comment or `string_agg` separator is now kept as written (#2232).

### `server::catch_panics` is public

Additive: `catch_panics(routes).layer(your_layer)` lets your layers see a panic 500 (#2168).

### `#[rustango::main]` reads `RUST_LOG` from `./.env`

With default logging it uses that value when the real `RUST_LOG` is unset. It sets no env vars; a bad `.env` is ignored (#2204).

### New `SchemaChange::AlterColumnComment`; `generated_as` changes are refused

makemigrations writes `AlterColumnComment` for a `db_comment` change and stops on a `generated_as` change; drop and re-add that column by hand. On PG a type change into a string now writes the field's whole type with no `USING` (#2239).

Binaries older than 0.60.3 cannot read a migrations directory that holds an `AlterColumnComment` file, so upgrade every checkout before pulling those migrations.

If an older `generated_as` edit was never migrated, makemigrations now refuses. Remove the field and run makemigrations (a DropColumn), add it back and run it again (an AddColumn), then migrate: the column comes back with the new expression.

### PG migrations create `citext` themselves

A migration, `apply_all_pool` and testkit table creation run `CREATE EXTENSION IF NOT EXISTS citext SCHEMA public` before a CITEXT column. It goes in `public` so every schema-mode tenant finds it. Where the role cannot create extensions, install it once by hand (#2240, #2269, #2271).

### A type change no longer writes a separate default op

makemigrations folds the new `DEFAULT` into `AlterColumnType`, so undoing it works on PG.

### `cursor_pagination` on a nullable column is logged, and will be refused in 0.61.0

It logs `tracing::error!` at build time (#2230), and will panic from 0.61.0 (#2265). Paginate on a NOT NULL column such as the primary key.

### ViewSet answers a bad filter with 400

An unknown `__lookup` or a value that does not parse (`?id=abc`, `?id__in=1,x`, `?flag__isnull=maybe`) now returns `400` instead of being ignored (#2227). With a filter backend registered, an unknown lookup is still passed to it. `iexact`/`contains`/... on a non-string field is a `400`.

### ViewSet skips empty filter values

`?field=` with an empty value no longer filters, on any field (#2226). It used to match `''` on a string field and nothing on a nullable one.

### Resolver caches are per registry

`invalidate_org_cache`, `invalidate_host_cache` and the testkit resolver resets still act on every registry in the process (#2077).

### Tenancy verbs reject stray arguments

`assign-role acme bob editor extra`, `set-operator-active alice bob --off` and similar used to ignore the extra word; they now fail. `set-superuser --on --off` fails instead of using the last flag (#1952).

`create-role --help` and `create-api-key --help` now return an error with the usage instead of printing it and exiting 0. A `--password` (or `--current`) value that starts with `--` is refused as a missing value. `create-operator`, `reset-operator-password`, `change-password`, `change-operator-password` and `create-api-key` now also take flags before the positionals.

### `[tenancy] apex_domain` now takes effect

If your config sets it, `Cli::with_settings` uses it when `RUSTANGO_APEX_DOMAIN` is unset (#1379).

### Admin search never covers a secret field

A `formfield_overrides = "x: password"` column is left out of `?q=` and autocomplete, even when `search_fields` names it (#2228). Only the `password` widget marks a secret: give `token` / `api_key` fields that widget too.

### A "view" object-permission hook now filters the admin list

Denied rows vanish from the list, autocomplete, FK facet names and FK cell names (#2267); pages may come up short, and totals, facet values and counts, date buckets and "has next" still see them. Use `register_admin_queryset!` to hide them everywhere (#2231). A password-widget field in `list_filter` gets no facet.

## 0.60.2

### `migrate-tenant-storage --to database` replaces the target's `public`

The target database's `public` must be empty, extensions included (the tenant's own are created there by the move, #2210), and droppable by the user: the database owner on PG 15+, else a superuser. Both are checked before anything moves. The new `public` is owned by that user, with `USAGE` granted to `PUBLIC` (#2189).

### `migrate-tenant-storage --to schema` needs PG 15+ with `CREATEDB`, or a superuser

It restores through a staging database (`rustango_stage_*`) on the registry server, which needs PG 13+ and, before PG 15, a superuser to rename `public`. The target schema must not exist yet. The extensions the tenant's objects use (`citext`, `pg_trgm`…) are created in the registry's `public` if it lacks them, but only trusted ones or those named with `--allow-extension <name>`; others, and a non-relocatable one (PostGIS), are refused up front. `--to database` applies the same rule on the target (#1864, #2210).

### The console connection probe returns JSON (#2144)

`POST <console>/orgs/test-connection` and `/orgs/{slug}/test-connection` now answer `{"status": "ok"|"bad", "message", "endpoint"?}` instead of an HTML fragment.

### Custom admin actions can require `delete` (#1818)

Register an action that deletes with `register_action_with_perm(.., ActionPerm::Delete, ..)`; `register_action` still checks `change`.

### Login limits warn when they count per process (#1809)

The first login logs a warning while the per-IP and global limits live in process memory; install `login_throttle::configure_shared(LoginThrottle::with_cache(limits, cache))` to share them.

### Error text no longer echoes secrets

`PoolError::UnsupportedScheme` holds just the scheme (empty if none), not the URL (#2172). `ConfigError::Shape` reads `` `section.key`: expected <type> `` and no longer quotes the value (#2159). Update any test that matched the old text.

### Admin CSRF cookie follows an outer `csrf::with_config` layer

The admin and tenant login forms now set and check that layer's cookie name, not always `rustango_csrf` (#2160).

### Provisioning runs store operator-safe failure text

New failed steps and runs store validation text or "Step failed (internal server error)"; the cause goes to the log (#2198). Rows already in `rustango_provisioning_events` and `rustango_provisioning_runs` keep their old text; clear them if they hold driver errors.

### Translations editor: an emptied cell deletes its override

The grid posts each shown value as a hidden `orig:<locale>:<key>` field; a cell shown non-empty and posted blank is deleted. A custom editor form must post those fields too, and can call `i18n::admin::apply_form` (#2091).

### SQLite: defaulted integer PKs are `BIGINT`

New tables and migrations create a non-`Auto` integer PK with a `default` as `BIGINT`, so the default applies. Existing tables keep the rowid column until rebuilt (#2137).

### ViewSet serializer PATCH runs in one transaction

The row is read with `FOR UPDATE` (SQLite: `BEGIN IMMEDIATE`), so a concurrent PATCH on the same row waits (#2010). A hand-written `ModelEntry` with an audited update runner but no `with_audited_update_record` keeps the old unlocked update, so its audit entry is still written.

### Host claims are transactional

Tenant edit and create now insert and delete a claim row in `rustango_org_hosts` inside their transaction (#2099).

### `GET /collections` returns at most 1000 rows

It used to return every collection. Page with `?limit=&offset=`; with no `?limit` it returns 1000 now and 100 from 0.61.0. `MediaManager::list_collections` is deprecated in favour of `list_collections_paged` (#1570).

### `GET /tags` is ordered by slug and paged

It used to return up to 1000 tags by usage; it now returns them by slug, with `?limit=&offset=` (default 1000 now, 100 from 0.61.0). `GET /tags/popular` still orders by usage (#1570).

### Wide recursive listings cap the offset

When a subtree has more collections than the backend's bind limit, `list_in_collection_paged` and `GET /collections/{id}/contents?recursive=true` refuse an `offset` above 10 000 with 400 (#1570).

### `tag` / `set_tags` take at most 1000 distinct slugs

More returns `MediaError::Other` (HTTP 400) and changes nothing (#1570).

### `#[rustango::main]` installs through `logging::Setup`

Same output as before. If a subscriber is already installed, it now warns on stderr instead of staying silent (#1493).

### MySQL batch upserts merge rows that collide in one statement

A `DoUpdate` batch with two rows on the same unique key now keeps the last one, as SQLite does; Postgres still rejects it (#2200).

## 0.60.1

### `seed-permissions` reports each failed tenant

It no longer stops at the first failure; it prints a `failed` line per broken tenant and ends with `N of M tenant(s) failed` (#2156).

### MySQL `PartiallyApplied` can report zero DDL

It is now also raised when only data operations committed, so `ddl_applied` can be 0, and by atomic unapply too (#2151).

Data operations before a DDL that fails to parse are now committed; they used to roll back. The error reports them.

### `bulk_insert_pool` validates rows

It and the `bulk_upsert_pool` / `bulk_insert_or_ignore_pool` model methods now return `ExecError::Query` for a row that breaks a field rule (`max_length`, `min`/`max`, `choices`, named validators) or names an unknown column (`UnknownField`), as `insert_pool` does (#2153).

### Render DDL outside the runner with `render_changes_between`

`render_changes_split_with_dialect` has no before-snapshot, so on MySQL it emits `DROP COLUMN` without the FK drop and fails (1828). Use `migrate::render_changes_between(changes, before, after, dialect)` (#2026).

### MySQL migrate lock name changed

The lock is now `rustango_migrate_<sha1 of DATABASE()>` (#1991). During a rolling upgrade an old and a new process on the same database do not exclude each other: upgrade them one at a time.

### `manager(ext = ...)` is gone

**Breaking:** drop the attribute and declare the trait yourself: `trait FooManagerExt: Sized { … }` plus `impl FooManagerExt for QuerySet<Foo>` (#2132).

### M2M writes validate against the through model

On a registered through model, `add` and `set` run its full `validate()`: `max_length`, `min`/`max`, `choices` and named validators, on every backend. A through model missing a manager column now gives `UnknownField` (#2136).

On MySQL, an `add` skipped as a duplicate sets the connection's `LAST_INSERT_ID()`, as other skipped inserts already did.

### Audited conflict bulk inserts run on PG and SQLite

On audited models `bulk_upsert_pool` and `bulk_insert_or_ignore_pool` no longer return `AuditUnsupported` on PG and SQLite; MySQL still does, except for an empty slice, which is now `Ok`. An audited model with no PK gets `MissingPrimaryKey` instead of `AuditUnsupported`. An audited `upsert` may now run two statements (#1795).

### Audited models have `save_partial`

`#[rustango(audit(...))]` models now get `save_partial` and `save_partial_typed`; an inherent method of the same name on such a model now clashes (#1744).

### One `through` table, one shape

Two `m2m` relations on one `through` table with different tables or columns (not just mirrored) are now a `MigrateError::Validation` in `makemigrations`, and a panic in the `SchemaSnapshot` builders (#2000). Give each its own `through`.

`M2MTableSnapshot` equality and order now ignore which end is the source, and new snapshots put the end that sorts first as the source. A mirrored pair no longer rebuilds the junction.

### `ConfigError::Parse` holds a `TomlSyntaxError`

**Breaking:** its `source` is now `config::TomlSyntaxError` (message and line only), not `toml::de::Error`. Read `message()` / `line_col()` (#2108).

### CSRF cookie `Secure` follows the layer

Under `csrf::with_config`, CBV and admin cookies take `Secure` from `CsrfConfig::secure`; plain-HTTP dev needs `allow_insecure_for_dev()`. Under a default `csrf::layer()` (and with no layer) they, and that layer's own cookie, follow the session `Secure` policy (#2117).

### ViewSet duplicate keys are 409

A ViewSet write that hits a unique or primary-key constraint now answers `409` (`"error": "conflict"`), not `400`. Clients that matched on 400 must accept 409 (#2075).

### `AppBuilder::serve` catches panics outside `api`

A handler panic is now a 500, but layers on the `api` router (headers, request id) do not see it (#2069).

### ViewSet throttles run after tenant resolution

Each tenant now has its own throttle budget; unknown tenants share one per client. `tenant_router` resolves the tenant through the mounted context auth uses, and takes no connection before the throttle (#2076).

### Hosts with a non-digit port are refused

`ALLOWED_HOSTS` (even `*`), tenant lookup, CSRF wildcards and `validate_url` now reject `host:port` where the port is not digits (#2043).

### `slugify` output for some non-ASCII input

`slugify` now folds via NFKD, so İ, Vietnamese letters and compat forms (`²`, `ﬁ`) keep a letter instead of being dropped. Stored slugs are not touched (#2092).

### Operator console

The console can be nested under a path prefix; its templates take `console_prefix` (#2007). Schema-mode and connect-check error texts changed (#1335).

### `tenancy::authenticate_*` return `PasswordVerified`

**Breaking:** `authenticate_user`, `authenticate_user_pool`, `authenticate_operator` and `authenticate_operator_pool` return `Option<PasswordVerified<_>>`. It derefs to the row; call `.complete(&pool)` (or `.complete_on(conn)`) after your second factor to store an upgraded hash (#2093).

### `AdminSession::impersonated_by`

**Breaking:** `AdminSession` has a new `impersonated_by` field; build it with `AdminSession::new`. In an impersonation `username` is empty: read `impersonated_by`. `actor()` returns an `AuditSource`; the i18n editor stores its token as `updated_by`, now `user:<id>` or `operator:<id>:impersonating` instead of a username or `operator:<name>`. Update any filter on it (#2110).

### `TenantSessionPayload::impersonation` takes a session id

**Breaking:** it takes a `sid` (the handoff `jti`), and the payload has a new `sid` field. Impersonation cookies from before this release are refused; open the tenant again from the console (#2038).

### `seal_flow` / `open_flow` take a `FlowScope`

**Breaking:** pass `FlowScope::new(purpose, tenant, provider)` (`""` tenant when single-tenant) at both ends. SSO logins in flight at deploy must restart (#1992).

### MCP agent tokens

**Breaking:** `issue_agent_token` takes the key's `secret_prefix`, `agent_token_still_valid_pool` takes it too, and `McpAgent` has a `secret_prefix` field. Agent JWTs minted before the upgrade are refused; clients re-mint (#1962).

### `MediaManager::pool()` returns `&sql::Pool`

**Breaking:** use `manager.pool().as_postgres()` where a `PgPool` was needed; it returns `Option<&PgPool>`, `None` on other backends (#2070).

### `create_collection` checks the parent

A missing or soft-deleted `parent` now returns `MediaError::Other("parent collection N is missing or deleted")` (400 over REST) instead of creating an orphan (#1573).

### MySQL refuses `on_delete = "set_default"`

InnoDB never enforced it: the parent delete failed with 1451. A migration that adds such an FK now fails to render on MySQL, as do `apply_all_pool` and testkit `create_tables_for`; pick another action (#1573).

### A `Host` with userinfo or a path is refused

`SslRedirectLayer` answers 400 and SSO login shows an error when `Host` is not `host[:port]` (#2173).

### `S3Storage` does not follow redirects

A 3xx from the endpoint is now an error. Point `S3Config` at the bucket's own region endpoint (#1780). A client passed to `with_http` keeps its own redirect policy; turn redirects off on it too.

### MCP JSON-RPC checks

A message with `"id": null` or a `jsonrpc` other than `"2.0"` is now an invalid request. HTTP Basic `client_id`/`client_secret` are form-urlencoded (RFC 6749), so a raw `%` or `+` in them must be encoded (#1963).

### `rustango_jobs.context`

`PgJobQueue::ensure_table_pool` adds a nullable `context` column (#1229). If you create the table in your own migration, add it there, then restart the workers:

- PostgreSQL: `ALTER TABLE rustango_jobs ADD COLUMN context JSONB;`
- MySQL: ``ALTER TABLE `rustango_jobs` ADD COLUMN `context` JSON;``
- SQLite: `ALTER TABLE rustango_jobs ADD COLUMN context TEXT;`

Without the column, or with another type, jobs run as `system`, as before. During a rolling deploy, 0.60.0 workers also run new rows as `system`.

### Tenant writes from a job

A job dispatched from the tenant admin records its user only on writes through the pool `tenancy::with_tenant` hands it for that tenant. Writes outside it, or through another pool inside it, record `system` (#2123).

## 0.60.0

### `verify_for_tenant` takes the `Tenant`

**Breaking:** call `auth.verify_for_tenant(token, &tenant)`. It refuses tokens not minted by `/login` or `/refresh`, and ended sessions (#2118).

### Strict CSP and the bundled admin

Put `'nonce-__RUSTANGO_NONCE__'` in `script-src` and `style-src` of `[security] csp` to run the admin without `'unsafe-inline'`. The `csp_nonce` module now also builds with `admin` (#1703).

### Basic-auth admins check CSRF

`protect_with_basic_auth` now refuses a POST without the `rustango_csrf` cookie and a matching `_csrf` field or `X-CSRF-Token` header. Scripts that post to it get 403 (#2131).

### Path-prefix tenant cookies use the prefix path

Tenant session, member session and SSO flow cookies set under a path prefix now carry `Path=/<prefix>`, not `Path=/` (#2098).

### `api::create_tenant` refuses what the CLI refuses

A bad slug or host, or a host, prefix or port another tenant uses, is now a `Validation` error (#2097).

### `user_model` validates the model

**Breaking:** `Cli::user_model` / `Builder::user_model` panic if the model lacks a required column. Add `password_changed_at` and `sessions_revoked_at` (`Option<DateTime<Utc>>`) to a custom user model (#1203).

### SQLite rebuilds tables for CHECK and composite FK changes

These ops no longer fail on SQLite (#2127); like other rebuilds, they refuse a table with a column the migration snapshot lacks. On PG, `render_changes_split_with_dialect` no longer emits the `DROP CONSTRAINT` of a UNIQUE drop: the runner finds the live name (#2133). `render_changes` still prints the usual name.

### `fresh_table` creates indexes

Test tables now carry the model's indexes (#2120): a test that inserted duplicate `unique_together` rows now gets a unique violation, and MySQL refuses an index over an unbounded `String`, as `migrate` does.

### `assert_num_queries` sees the PG `_on` reads

A block using `fetch_on`, `count_on` or another `_on` read now counts its queries (#1561); an expectation of 0 written around one fails.

### MySQL refuses a DB-default integer PK

An insert that leaves a non-`Auto` integer PK to its DB default fails with `GeneratedPkUnreadable` on MySQL (#1986). Set the PK or use `Auto<i64>`.

### Job queue `shutdown()` drains

`shutdown()` now waits up to `shutdown_grace` (default 5s) for running jobs; `InMemoryJobQueue` used to abort at once. Aborted jobs and parked retries stay queued for the next `start()` (#1255, #1677). An aborted job runs again from the start, so make jobs idempotent.

### `serve_until_drained(listener, app, drain)`

**Breaking:** it takes a `TcpListener` and an `axum::Router` instead of a serve closure, always adds `ConnectInfo<SocketAddr>`, and needs an axum-enabled feature such as `admin` (#1948). Other listeners or services now call `axum::serve` directly.

```rust
// before
serve_until_drained(|stop| axum::serve(listener, app).with_graceful_shutdown(stop), drain).await?;
// after
serve_until_drained(listener, app, drain).await?;
```

### `audit::save_one_with_diff` takes the BEFORE query

The macro-support function takes `&SelectQuery` (build it with `audit::before_image_query`) instead of a pk column, pk value and three column lists (#2061).

### `ModelForm::validate_unique_together` skips partial unique indexes

Like the serializer check; the database still enforces them (#2011).

### `auto_create_permissions(&PgPool)` seeds the reserved codenames

It now seeds `auth.access_admin`, the audit codenames and `extra_permissions`, like `auto_create_permissions_pool` (#2061).

### Background work keeps its caller's audit source

`InMemoryJobQueue` jobs and `Scheduler` ticks now run with the audit source and timezone of the scope they were dispatched or registered in, not `system` and UTC (#1229). A `run()` that re-enters `audit::with_source` overrides it. Reports counting `system` rows will drop.
A tenant admin user's id is recorded only on that tenant's writes (a `for_each_tenant` pass); elsewhere it is `system`. Tenant handlers that set a user source should use `audit::with_tenant_source`.

### OpenAPI `Schema` has no `nullable` field

**Breaking:** `Schema.nullable` is gone and `Schema.type_` is a `SchemaType`; call `.nullable()` instead (#1922). A new `any_of` field holds a nullable `$ref`. ViewSet request bodies are now inline schemas, not `$ref`s to the item schema.

### Re-creating a deleted media collection

`create_collection` hard-deletes a soft-deleted collection with the same slug (#1677).

### `AlterColumn*` no longer refused on MySQL and SQLite

A type, nullability, default, length or UNIQUE change now applies instead of failing with "not yet supported" (#1676); new migrations need no RunSQL workaround; leave applied ones as they are. MySQL relies on strict `sql_mode` to refuse a shrink that would truncate. SQLite keeps a value its new type cannot convert (column affinity), where PG and MySQL refuse it.

### `on_delete` changes are migrated

The first `migrate` after upgrading writes a system migration that fixes the framework's cascading FKs, and `makemigrations` emits `AlterFkOnDelete` for your own (#1557). The 0.57.7 catalog check and manual `ALTER` are no longer needed. On SQLite this, and every `DropColumn`, rebuilds the table, which fails if the table has a column the migration snapshot lacks. An atomic SQLite migration that rebuilds a table cannot also hold RunSQL; split it or set `atomic: false`.

**Breaking:** `SchemaChange` has a new `AlterFkOnDelete` variant, and `RenderedBatch` a new `rebuild` field; both are now `#[non_exhaustive]`, so match with `_` and build a batch from `Default`. On SQLite, `render_changes_split_with_dialect` returns no statements for `DropColumn` or `AlterFkOnDelete`: the work is in `rebuild`, which only the migrate runner can apply. Only single-column FKs are dropped by name before a `DropColumn` or an on_delete change.

## 0.59.19

### Bearer tokens need a login session

`require_bearer` and `/api/auth/me` refuse access tokens not minted by `/login` or `/refresh` (e.g. from `JwtAuth::lifecycle().issue_access_with`), and tokens after a logout or password change (#2086).

### `OnAuthSuccess` takes an `AuthSuccess`

**Breaking:** write `Arc::new(|login: AuthSuccess| Box::pin(async move { .. Ok(Redirect::to("/").into_response()) }))`. Find users by `login.identity_key()` (#1989).

### `WebhookEvent` has `body` and `signature`

**Breaking:** `signing_secret`, `signature_format` and `payload` are gone; sign with `webhook::sign` (#1852). Drain the webhook queue before upgrading: older queued jobs fail to decode.

### Provision webhook secrets are at least 32 bytes

**Breaking:** `WebhookConfig::secret` is a `WebhookSecret`; `WebhookConfig::new` panics on a shorter key (#1850).

### CBV CSRF follows the outer layer

With an app-wide `CsrfLayer` (e.g. `Cli::with_csrf_config`), template views use its cookie name and origins; forms posted with the old `rustango_csrf` cookie need a reload (#1722). A CBV defers to that layer only when it checked the token: on a path its `exempt_prefixes` skip, the CBV still requires one.

### `webhook::sign` returns a `Result`

**Breaking:** add `?` or `.expect(..)`; an empty key is `Err(EmptySigningKey)` (#1850).

### Template views and ViewSet writes respect soft delete

On a `#[rustango(soft_delete)]` model, `DeleteView` and `delete_selected` now stamp the column instead of deleting, the other template views 404 on deleted rows, and no form or ViewSet body can set the column (#2082, #2074). Use `soft_delete::restore` to undelete.

### Admin creates need the audit table

An admin create of a model with `audit(...)` now fails without `rustango_audit_log`, as edits do (#2101). `manage migrate` creates it.

### Admin `change_password_url` is a full path

`admin::Builder::change_password_url` and the `[routes] change_password_url` settings key are linked as given, no longer prefixed with the admin path (#2102).

### `sqlmigrate_one` takes a dialect (#2025)

**Breaking:** pass the target backend, e.g. `sqlmigrate_one(dir, name, pool.dialect())`; `manage sqlmigrate` and `migrate --dry-run` now render for the pool's backend.

### `Dialect::acquire_session_lock_sql` no longer waits (#2027)

It returns a try-lock (`pg_try_advisory_lock`, `GET_LOCK(?, 0)`) that yields whether it was taken; a custom dialect must follow suit.
`MigrateError` gains `LockTimeout`, returned only under `migrate::with_lock_timeout`.

### Schema-mode FK targets are schema-qualified (#1718)

Migrations on PostgreSQL pin `REFERENCES` to the session's schema, so a tenant FK to a table its schema lacks fails instead of binding to `public`. Registry-scoped models stay unqualified.

### Cache and derive behaviour

- `InMemoryCache::set_forever` entries are not evicted and do not count toward the budgets, up to `DEFAULT_MAX_PINNED_BYTES`/`_ENTRIES` (`with_max_pinned_bytes`/`_entries`); past them they are stored evictable.
- `DatabaseCache::ensure_table` now also creates the `expires` index (best effort); run it once on existing tables.
- `#[derive(Model)]`: `citext`, `vector(dims)` and `geometry(srid)` on a field of another type are now compile errors.
- A field `index` on a non-snake_case field now indexes its real column (`userName`, not `user_name`).
- `M2MManager::add` / `GenericM2MManager::add` on MySQL now return data errors (truncation, FK) that `INSERT IGNORE` hid.

## 0.59.18

### `with_rollback` hands the closure an `AtomicTx`

**Breaking:** write `insert_tx(&mut *tx.lock().await?, &q)` where you passed `tx` (#1761). A nested `atomic()` on the same pool is now a savepoint; drop the guard before it or a `bulk_insert_pool`, or they fail with `NestedAtomic`.

### Admin edits need the audit table

An admin edit of a model with `audit(...)` writes its audit row in the UPDATE's transaction, so a missing `rustango_audit_log` table now fails the edit (#2060). `manage migrate` creates it. Other models still log best-effort.

### Webhooks with private targets still refuse cloud metadata

`allow_private_targets` no longer reaches `100.100.100.200`, any `169.254.0.0/16` address or `fd00:ec2::/32` (#1821).

### `CreateView` on MySQL fails closed for some audited models

An audited model whose PK the database generates and is not an integer (a UUID default, say) cannot report the new PK on MySQL, so `CreateView` now fails instead of saving it unaudited (#1821).

### Schema-mode tenants cannot use `public`

Provisioning and `create_tenant` refuse a schema named `public` (#1868). Rename any such tenant's schema.

### Tenant hosts must be unique

Editing or provisioning a tenant with a host another tenant uses (base or extra) is refused (#1931). The console edit form now rejects a host with a port, a bad `path_prefix` or `port`. A path prefix or port another tenant uses is refused too.

The `<slug>.<RUSTANGO_APEX_DOMAIN>` default host is validated, so an apex with a port (`localhost:8080`) now fails provisioning. Set the apex without the port.

### Derived tenant URLs keep only TLS options

`tenant_url_on_registry_server` copies only the `sslmode`/`ssl-*` keys from the registry query; set any other option on the tenant URL itself.

### Mail config errors

`email::from_settings` returns `MailError::Config` for `backend = "file"` without `file_email_dir` and for unknown backends, instead of using the console (#1948). An SMTP 550–555 refusal is the new `MailError::Rejected`, which `is_retryable()` is false for; an auth failure (535) stays `Transport`.

### Impersonation username

An impersonation session's username is `operator:<username>`, not empty (#1939).

### Direct media uploads

**Breaking:** `Storage::presigned_put_url` takes a `content_length: Option<u64>`, and a backend that presigns PUTs
must implement the new `Storage::metadata`, or `finalize_upload` errors. `UploadTicket` gains `content_type`;
the browser must send that header and exactly `size_bytes` bytes.

**Breaking:** `Storage::presigned_put_url` takes `&PutConditions` instead of the type and length. Direct-upload PUTs
must also send `If-None-Match: *` (all of `UploadTicket.headers`); allow that header in the bucket's CORS rule.

`purge_pending` now also deletes old `Failed` rows, and the storage object of every row it purges.

`begin_upload` refuses a declared size over 100 MiB; raise it with `MediaManager::with_max_upload_bytes`.

Storage keys with an empty or `.` segment (`a//b`, `./a`, `a/`) are now `InvalidPath`.

### `save_uploads` keeps nothing on error

Any error now deletes the files the request already saved, not only `TooManyFiles`. Random key prefixes are UUIDs, not nanos.

## 0.59.17

### Number filters round halves up (#1896)

`floatformat`, `numberformat::format`, `format_number` and `format_currency` round half away from zero on the shortest decimal form, so `2.5` gives `3` (was `2`).

### Stricter email, nullable bools and `timesince` (#1897)

`validate_email` no longer trims: `" a@b.com"` fails, so trim before saving. A missing nullable `Option<bool>` form or JSON key saves `NULL`, not `false`.
`save` checks every column, so a stored row with a spaced email now fails its next save, even of another field. Trim stored data first: load the rows, set `row.email = row.email.trim().to_owned()`, `save`. `objects().update().set(..)` checks only the set columns.
`timesince(.., depth)` drops units after an empty one: a year and three days is `"1 year"`.

### `plural_category` can return `"zero"` and `"two"` (#1921)

Arabic, Hebrew and Slovenian now use those CLDR categories; add the forms to plural catalogs (a missing form falls back to `"other"`). `Locale::as_str` turns `_` into `-`.

### `slugify` folds accented Latin letters (#2048)

New slugs for accented titles change (`"Café"` → `"cafe"`, was `"caf"`); stored slugs are untouched. `unique_slug` falls back to `"untitled"`.

### SSO email verification and forwarded hosts (#1842)

**Breaking:** a GitHub login now also calls `/user/emails` (needs the `user:email` scope or
the app's email permission); a 403 or 404 there means no verified email, any other failure
fails the login. Facebook emails are never
verified, so email linking skips them. Behind a proxy, name it in `RealIpLayer::trust_proxies`
or member SSO builds `redirect_uri` from `Host`. Tenant SSO, admin SSO and the MCP discovery URLs
read `X-Forwarded-Proto` only from such a proxy too, else assume `https`. A proxy counts as trusted
only when it also sends the configured client-IP header (`X-Forwarded-For` by default).

### Passkey challenge and counter API (#1841)

**Breaking:** `seal_challenge` takes a `CeremonyPurpose`; `open_challenge` takes the same
purpose and a cache, and is async. `verify_authentication` returns `AuthenticationOutcome`
(`.sign_count`, `.user_verified`); `update_sign_count` returns `SignCountUpdate`: refuse the
login unless `.is_accepted()` (`Stale` is a clone or a lost race). Tokens sealed before
the upgrade no longer open. The `passkey` feature now enables `cache`.
A credential whose stored counter is non-zero and which now reports 0 (a reset or cloned
authenticator) fails with `CounterRegression`. The user removes that passkey and registers it again.

### `[auth] argon2_*` now apply (#1728)

New hashes use `argon2_memory_kib` / `argon2_iterations` / `argon2_parallelism` when set;
check them before deploying. Existing hashes keep verifying at their own cost.
Built-in logins store a new hash when the old one is weaker, which also ends that
user's other sessions. Until every user logs in once, login time differs between old-cost
and unknown accounts, which tells an attacker which accounts exist. Custom login code can
call `passwords::upgrade_stored_hash`.

### JWT refresh honours logout (#2036)

A cookie logout now also ends that user's JWT refresh chains; clients must log in again.

### `confirmed_secret_checked` errors on an undecodable secret (#1875)

It returned `Ok(None)` (no second factor); it now returns `Err`, also for a secret under 10 bytes
(`TotpSecret::from_base32` refuses those). `confirmed_secret` is deprecated: a read error looks like
no device, so use `confirmed_secret_checked`. `Debug` of `TotpSecret`,
`AdminTotp` and `Signer` no longer prints the secret.

### `runserver` auto-migrate and the registry run apply the system chain first (#2056)

`runserver` now applies the system chain like `manage migrate`. `migrate_registry` applies it before the project's registry migrations, not after.

### Framework tables a project's own migrations create get new columns (#2052)

`migrate` adds missing framework columns to them after the project chain; a NOT NULL column without a default on a table with rows fails until added by hand (an empty table is fine, #2066).

### A migrate inside a running migrate is an error (#2055)

A callback or observer that migrates while the outer run holds the lock now gets an error, not a hang. Migrate from `post_migrate` instead: it fires after the lock is released.

## 0.59.16

### Custom admin views need `change` for writes

**Breaking:** under `with_user_perms`, grant `{table}.change`, or declare `perm = "…"` on
`register_admin_view!`, for POST/PUT/PATCH/DELETE views. Without it only a declared `perm` is checked.
`AdminCustomView` gains a `perm` field; struct literals must set it.

### Admin list URL filters are allow-listed

`?<field>=` is ignored unless the field is in `list_filter` or `list_display`, an FK, or an inline's parent column (#2031). Add the field to `list_filter` to keep a bookmarked filter.

### `success_url` placeholders are percent-encoded

`{pk}` and `{column}` values in a `CreateView`/`UpdateView` `success_url` are encoded as one path
segment, so a `/` in the value becomes `%2F` (#1862).

### Admin inlines enforce `max_num` and use `INITIAL_FORMS`

A save that adds inline rows past `max_num` re-renders with an error; slots past `INITIAL_FORMS` are inserts (#1717).

### The ViewSet list follows the model's `default_order` (#2047)

With no `.ordering(..)` the list uses `default_order`, then the PK.

### ViewSet `DELETE` soft-deletes a `#[rustango(soft_delete)]` model (#1998)

It stamps the column; soft-deleted rows then read as `404` and leave the list.

### `CreateView` answers a duplicate unique value with `422` and the form (#2033)

A template must render `form.errors` (`__all__` for a row-level error) to show it.

### `list_params::parse_ordering` with an empty allow-list sorts on nothing (#1996)

Pass the sortable names explicitly; empty no longer means every field.
`ViewSet::ordering_fields(&[])` now disables `?ordering=` instead of allowing the rendered fields.

### ViewSet bulk create takes at most 1000 rows (#1999)

More is a `413` (raise with `max_bulk_create(n)`); each row spends one `create` throttle unit.
A bulk larger than the `create` throttle's `max` is a `413`; a throttled request no longer counts.

### ViewSet `QUERY` shares the `list` throttle with `GET` (#1997)

A client that sends both now spends one budget, not two.

### Handler panics are caught (#1541)

`Cli` and `server::Builder` turn a panic into a `text/plain` 500 with body `internal server error`, carrying CORS and the security headers; a panic hook you rely on still runs. A panic inside a streaming response body is not caught.

### `EtagLayer::default()` caps at 4 MiB; streams are not tagged (#1866)

The derived default had no cap. A body with no size hint (stream, SSE) or over the cap now passes through without an `ETag`.
`MethodOverrideLayer` answers `413` to a form over `body_limit` instead of forwarding an empty POST.

### CORS adds `Vary: Origin` more often (#1867)

Refused origins and any-origin mode now send it, so shared caches key on `Origin`.
A preflight that echoes the requested headers also varies on `Access-Control-Request-Headers` and `-Method`.

### `negotiate` honours `q=0` and specificity; flash cookies are byte-capped (#1957)

`negotiate` returns `None` for a type the client refused with `q=0`; a NaN or infinite q counts as the default. `messages::push` drops the oldest messages past `MAX_COOKIE_BYTES`, and truncates a newest message that alone is too long.
Use `WsHub::upgrade(ws)` instead of `ws.on_upgrade(.. ws_handler ..)` so `max_message_bytes` applies before buffering.

### Template fragment keys change (#1884)

`make_template_fragment_key` hashes length-prefixed parts; cached fragments miss once after upgrade.

### `TestClient` acts like a browser (#1958)

`logout(Some(path))` no longer clears the jar first; only the server's `Set-Cookie` removes cookies. Requests now carry `Host: testserver`, `Origin` on unsafe methods and a `127.0.0.1` `ConnectInfo`.
An empty `Set-Cookie` value is stored, not deleted; `TestResponse` has a new `header_map` field, so struct literals need it.
Redirects follow Fetch: 301/302 turn only `POST` into `GET` (PUT/DELETE repeat); `Origin` is `https://` when the test sends `X-Forwarded-Proto: https`.

### `truncate_tables` and `Fixture` loads are one transaction (#1959)

A failing table or row rolls back the whole call. Fixture keys for a model table must be its fields, and values are typed from them.
With two models on one table, the one whose fields cover the keys wins, then the project's own; a tie is an error.

### Page cache skips requests with no resolved tenant (#2045)

Apex or marketing routes that resolve no tenant are no longer cached. Set `CachePageLayer::tenant_agnostic(true)` on routes that are the same for everyone.

### `DynamicForm` enforces required checkboxes (#1895)

A `boolean` field marked `"required": true` (or `required: true` in Rust) must now be ticked. Checkboxes without it stay optional.

### `Settings.secret_key` removed; repeat soft delete returns 0 (#1929)

The field was never read; sessions use `RUSTANGO_SESSION_SECRET`. A key left in TOML is ignored.
`soft_delete` on a deleted row, and `restore` on a live one, now return `0`.

## 0.59.15

### The standard tenant chain drops the `X-Org` fallback (#1856)

A request is resolved by host only. To keep header routing, add `HeaderResolver::default().allow_only([...])` via `Builder::header_resolver`, `Cli::tenant_header` or `ChainResolver::push`.
`PortResolver` matches the `ListenerPort` extension that `Builder::serve` inserts; add it yourself if you serve another way.

### S3 with an `endpoint` and `path_style = false` puts the bucket in the host (#1904)

Requests go to `<bucket>.<endpoint-host>`; set `path_style = true` for MinIO-style URLs. `exists` now errors on a 403/503.

### `Storage` gains `save_with_content_type` (#1904)

A provided method; a `Storage` impl with its own method of that name must rename it.
`MediaManager::save_bytes` stores HTML, XML, SVG, JS and malformed MIMEs as `application/octet-stream`; the row keeps the declared type.

### Static files send an `ETag`; `EtagLayer` keeps an existing one (#1531)

`EtagLayer` no longer rehashes a response that already has an `ETag`, nor tags a `206`. A compressed response gets a weak ETag and no `Accept-Ranges`.

### M2M destination keys are `impl Into<SqlValue>` (#1950)

`add` / `remove` / `contains` take any key and `set` any `&[K]`; integers still bind as `i64`.
An empty `set(&[])` needs a type now: `set::<i64>(&[])`, or call `clear()`. `all_as::<K>()` takes a
`FlatScalar` key. A key the junction column can't hold is an `ExecError::Query(TypeMismatch)`.
**Breaking:** `M2mChangedContext::dst_pks` is `Vec<SqlValue>`. A bad URL PK in a template view is a 404.

### ViewSet `__in` lists cap at 1000 values (#1865)

A longer `?field__in=` / `?field__not_in=` list is a 400, as are lists summing past the dialect's bind
limit (less 1000). `InListTooLong` is an enum. Split larger lookups into several requests.

### `ListView` falls back to `default_order` (#2005)

A `ListView` with no `order_by` now sorts by the model's `default_order`, then the PK.

### `slugify` keeps non-ASCII-only text (#1919)

`slugify("Привет мир")` is `"привет-мир"`, not `""`. Mixed text still drops non-ASCII letters.

## 0.59.14

### `RustangoError` status changes (#1955)

DB errors inside `Auth`/`AuthFlow`/`BulkAction`, `Env`, `JwtIssue` and hashing errors are now `500`; `Busy` is `503`.
Their message is withheld unless `RUSTANGO_DISCLOSE_ERRORS` is set.

### `/ready` drops each check's `error` field (#1840)

Call `HealthRouter::show_errors()` to keep it on an endpoint only operators reach.

### `CompressionLayer` skips streams and `206` (#1954)

A body with no exact size hint (`Body::from_stream`) is now sent uncompressed instead of buffered.

### ViewSet form bodies are validated (#1993)

A form-urlencoded write that broke a serializer rule now gets the same `422` as JSON.

### ViewSet ignores a renamed field's model column on write (#1994)

With `#[serializer(source = "body")] content`, send `content`; a `body` key is now dropped.

### A UUID-default column added to a filled SQLite table is nullable (#1987)

SQLite can't add a `gen_random_uuid()` DEFAULT to a table with rows, so the column is backfilled and left nullable with no DEFAULT;
the ORM binds the value on insert. MySQL's DEFAULT `UUID()` gives v1 UUIDs, not v4.

### SQLite `now()` columns added to a filled table get a fixed default (#2017)

SQLite can't add a `now()` DEFAULT to a table with rows, so the column's DEFAULT is the time of the migration.
The ORM binds `auto_now_add` / `auto_now` on insert; raw `INSERT`s that omit the column get that fixed time.

### `migrate` fails when the system chain can't be generated (#2014)

`migrate`, `migrate-registry` and `migrate-tenants` now return the generation error instead of applying a stale
`system/migrations/` chain. A read-only image must ship an up-to-date `system/migrations/`.

### Tenant migrate verbs fail on a failed tenant (#1844)

`migrate-tenants`, the combined `migrate` and `migrate --fake --all-tenants` return an error (non-zero exit)
when any tenant failed, after printing the full report. Deploy scripts that relied on exit 0 now stop.

### Tenant admin change-password needs 8 characters (#1874)

A tenant user can no longer set a new password shorter than 8 characters (counted as characters, not bytes).

### Admin hides soft-deleted rows (#1918)

A `#[rustango(soft_delete)]` row no longer shows in the admin once deleted; its detail page is a 404.
Use the list's "Show deleted rows" link (`?trashed=1`) to see and restore them. `trashed` is now a reserved list param.
The trash list offers only `restore_selected`; a custom `list.html` posts `trashed=1` with the action to return there.

### Admin facet and date counts follow the filters (#2004)

Facet and date-strip counts now match the filtered list, not the whole table. The year strip lists at most
the newest 200 years (`MAX_YEAR_BUCKETS`). `values()`/`aggregate()` dicts on PG/MySQL return `SqlValue::Date`/`DateTime`
where they gave `Null`; code matching on `Null` or `String` for those cells must match the new variants.

### Admin pre-signals and per-row bulk-action signals fire (#1928)

Receivers on `admin_pre_save` / `admin_pre_delete` now run. `delete_selected` sends delete signals per row;
`restore_selected` and custom actions send `admin_pre_save`/`admin_post_save` with `change = true` per row.
A refused action, or `restore_selected` on a model without soft delete, sends none.

### Natural PKs are form input on create (#1725)

`CreateView` and `ModelForm::new` now render, require and insert a non-`Auto` PK field. A form that relied on it
being dropped must `.exclude` it. New: `core::WriteKind` and `FieldSchema::accepts_input` / `is_rust_side_uuid`.

### Logout ends a user's sessions on every device (#1855)

`User`, `Operator` and `AdminUser` gain a nullable `sessions_revoked_at`; run `migrate` (struct literals need the field).
Cookies are stateless, so logout ends all of that user's browser sessions, not only this one. Call
`member_auth::logout(pool, &user)` instead of `clear_cookie()` alone. An impersonation logout leaves the operator signed in.
`HandoffPayload` gains `iat` (struct literals need it). `authenticate_user` now reads through the ORM, so a tenant
`rustango_users` missing a column errors instead of filling a default.

## 0.59.13

### Admin `list.html` gets `hidden_params` (#1916)

A custom `list.html` should loop `hidden_params` (not `active_filters`) for the search form's
hidden inputs, so a search keeps custom filters and the date drill.

### Admin list falls back to `default_order`; lists end on the PK (#1917)

An admin list with no `admin(ordering)` now sorts by the model's `default_order` before the PK.
`ListView` and admin `ORDER BY` gain a trailing PK column when the sort does not include it.

### ViewSet `PATCH` validates over the stored row (#1995)

A serializer `PATCH` now loads the row once before the update. `ModelSerializer` gains a defaulted
`validate_patch`; a hand-written impl keeps the old body-only check unless it overrides it.

### Feature flags never expire by default (#1956)

Flag writes no longer carry a 1 hour TTL. To keep the old expiry, call `.ttl(Duration::from_secs(3600))`.
They go through the new defaulted `Cache::set_forever`; a custom cache that wraps another must forward it.

### `check --deploy` flags an ungated admin (#1627)

An app that builds `admin::router(pool)` or a `Builder` without `with_session_auth`
now gets an `[admin]` warning. Add the login, or ignore it if you gate the route yourself.
`tenant_mode()` alone no longer silences it.

### `admin::Builder::new` cookies follow the secure-cookie policy

They are `Secure` on the prod tier or when `[security].secure_cookies` is on, and under `manage` it
defaults to on. So a dev config without it gets `Secure` cookies and login fails over plain HTTP:
add `[security] secure_cookies = false` to `config/dev.toml`, or call `.secure_cookies(false)`.

### Commit and ship `system/migrations/` (#1988)

Without it, `migrate` regenerates the chain and checks the live schema instead of the ledger,
for the registry and every tenant. Commit it and add `COPY system /app/system` to an existing `Dockerfile`.

### `manage`-only builds log requests (#1514)

A build without `admin` (the `api` template) now sends `X-Request-Id` and writes
`rustango::access_log` lines. Turn the log off with `[logging] access_log = false`.

## 0.59.12

### Edited constraints now migrate (#1881)

**Breaking:** the next `makemigrations` picks up CHECK, EXCLUDE, composite FK and M2M edits it
ignored before. An edited M2M is dropped and recreated, so its rows are lost: copy them first.

### Shrinking `max_length` no longer truncates (#1878)

**Breaking:** on PostgreSQL the migration now fails when a value is longer than the new length.
Shorten those values first.

### Drop order in new migrations (#1879)

Only newly written files use it. An unapplied file that drops a column before its index,
or a parent table before its child, still fails on SQLite and MySQL: regenerate it.

### `AddColumn` adds the FK and UNIQUE (#1877)

**Breaking:** a migration that adds a `ForeignKey` or `unique` column now creates the constraint,
so it fails on rows that break it. Columns added by earlier migrations still lack it.
SQLite leaves out the FK of a column with a default (it refuses one on a table with rows) and warns.

### UNIQUE constraints are named (#1880)

`CREATE TABLE` writes `CONSTRAINT <table>_<column>_key UNIQUE (<column>)`; PG names do not change.
**Breaking** on MySQL: new tables name the unique index `<table>_<column>_key`, not after the column.
Two UNIQUE columns that map to one name (`a_b.c`, `a.b_c`) now fail to render: rename one.

### Integer division and PostgreSQL date lookups (#1900)

On MySQL, `F("n") / 2` over integers now truncates (7 / 2 = 3), as on PostgreSQL and SQLite.
On PostgreSQL, `__date`/`__hour`/… and `trunc_*` on a `DateTime` column use UTC even after `SET TIME ZONE`.

### MySQL `Decimal` columns are `DECIMAL(65, 28)` (#1899)

New tables get the wider type; existing `DECIMAL(38, 10)` columns keep rounding past 10 places.
Widen them with `ALTER TABLE t MODIFY c DECIMAL(65, 28)`. SQLite still keeps ~15 significant digits.
Read-back values carry 28 decimal places (`1.5000…`); call `Decimal::normalize()` before display.

### JSON comparisons match across backends (#1898)

SQLite `as_text` JSON paths now yield text: compare them to `'1'` / `'true'`, not to `1`.
SQLite still formats some values unlike PostgreSQL: `1.50` is `'1.5'`, `1e2` is `'100.0'`, big integers lose digits, objects have no spaces.
On MySQL, `as_text` of a JSON null is now SQL NULL, not `'null'`.

### Audit feed codenames are `rustango_audit_log.view_feed` / `.clean_feed` (#1979)

Grant these instead of `audit.view` / `audit.delete`. The old names are ignored once a model uses table `audit`.

### `InlineFormPanel` gains `more_rows_filter` (#1977)

A struct literal needs the new field. Panels past the formset cap show only the first rows.

### MySQL refuses an INSERT whose DB-default PK is not an integer (#1978)

`insert_returning_pool` returns `GeneratedPkUnreadable` before writing; it used to insert, then fail.
Submit the PK (or use `default_uuid_v7`) for such models on MySQL.

## 0.59.11

### Relation `SUM` decodes by column type (#1944)

`annotate_sum` over a relation's float column now reads back as `f64`, not `i64`.
Grouping a `union()` by a `.join()` column now fails with `QueryError::GroupByJoinUnreachable`.

### `upsert` targets the PK over a field `index(unique)` (#1935)

**Breaking:** a model whose only unique index is a field `index(unique)` or a `unique_when`
now upserts on the PK, so a new row with a taken value fails with a unique violation instead of
updating the existing row. To target the column, declare `unique_together = "col"`.

### `values()` returns `SqlValue::Uuid` for a Uuid column on MySQL (#1901)

**Breaking:** MySQL gave `SqlValue::String`; match on `SqlValue::Uuid` as on the other backends.

### `QuerySet::paginate` orders by PK when unordered (#1890)

A queryset with no `order_by` now pages in PK order instead of the database's scan order.

### `Dialect::write_conflict_clause` takes the model (#1887)

**Breaking:** a custom `Dialect` adds a `model: &ModelSchema` argument. On MySQL,
`insert_or_ignore` now returns `false` on a skip, and a skipped `DoNothing` through
`insert_returning_pool` is `RowNotFound`, as on PostgreSQL.

## 0.59.10

### Tenancy `migrate` verbs refuse unknown flags (breaking)

`migrate-registry` / `migrate-tenants` used to drop every flag and run the real apply;
now an unknown flag is an error. Use `migrate-tenants` for a tenant-scoped target.

### Scaffolder refuses keyword names

`make:*` and `cargo rustango new` now refuse names like `Type`, `std` or `crate`; the
code they generated for them did not compile.

### `dumpdata` / `loaddata` fail instead of losing rows (breaking)

`dumpdata` now errors on a model with an Array, Range, HStore, Vector or Geometry column;
leave it out with the new `--exclude app.Model`. `loaddata` exits non-zero if any row was skipped.

### Tenancy user and permission verbs refuse unknown flags (breaking)

`grant-perm`, `revoke-perm`, `create-user` and the host verbs now fail on a flag they don't
take. A password typed at the prompt is no longer trimmed: one set with a leading or
trailing space before now logs in without it.

### Shutdown drains for 20 s, then closes

`runserver` no longer waits forever for open connections after SIGTERM. Set
`[server] shutdown_timeout_secs` to change it, under your orchestrator's grace period.
`ServerSettings` gained that field, so a struct literal needs `..Default::default()`.
A webhook delivery whose earlier run failed now provisions again instead of returning
`duplicate: true`. `WebhookConfig` gained `stale_run_after`; build it with `WebhookConfig::new`.

### `email::from_settings` returns `Result` (breaking)

Add `?`. A `backend = "smtp"` that cannot be built used to fall back to `ConsoleMailer`;
it is now an error. Replace `smtp_tls = "tls"` with `"implicit"` (what it meant) or
`"starttls"`. Match `MailError` with a `_` arm. `SmtpMailer` refuses custom envelope headers
such as `Bcc` or `Subject`; set them on the `Email` fields.

### A broken config fails boot (breaking)

`Cli::run` now returns an error when `config/` exists but does not load, for example
`RUSTANGO__SECURITY__SECURE_SSL_REDIRECT=1` (use `true`). It used to warn and run without
allowed hosts, security headers or login limits. Fix the value the error names.

### Tenant moves reach every server

After `edit-tenant --database-url` or `migrate-tenant-storage`, running servers switch within
30 s without a restart. The CLI no longer claims it evicted their pools.

### Tenant purge deletes extra hosts

`purge-tenant` now deletes the tenant's `rustango_org_hosts` rows and sets `active = false`
before it drops anything, so a failed purge leaves an inactive tenant you can purge again.

## 0.59.9

### `DatabaseCache::incr` keeps the first TTL

**Breaking:** `incr` no longer moves the TTL on each call, and an `i64` overflow is an error.

### Change-password misses lock the account

**Breaking:** five wrong current passwords on a change-password form lock the account
like failed logins; the form and the login page answer 429 until the lock ends.

### Uploads: active types refused, `max_files`, `with_uploads`

**Breaking:** with no `allowed_extensions`, `save_uploads` refuses HTML, SVG, XML and JS
(`uploads::ACTIVE_EXTENSIONS`); list one to accept it. More than 20 files per request is
`UploadError::TooManyFiles` (raise with `.max_files(n)`). `UploadConfig` and `UploadError`
are `#[non_exhaustive]`: build configs with `UploadConfig::new(..)`, add a `_` match arm.
Mount upload directories with `with_uploads` instead of `with_static`.

### ViewSets with open write actions warn

No behaviour change: a ViewSet whose write actions have no codenames still serves them, but
logs a warning at mount. Add permissions, `.read_only()`, or `.allow_anonymous()` to silence it.

### `m2m_changed`: `src_pk` is a `SqlValue`

`M2mChangedContext::src_pk` changed from `i64` to `SqlValue`. Compare with
`SqlValue::I64(n)`, and log it with `?ctx.src_pk`.

### UPDATE validates field rules

Updates now fail with `QueryError::MaxLengthExceeded`, `OutOfRange`, `InvalidChoice` or
`ValidatorFailed` where they used to write. `ModelForm` returns these as field errors.

### Template views: typed form and filter values

Form errors for bad input now use the `FormError` text. A `ListView` filter value that
is empty or does not parse as its field type is ignored instead of matching nothing.

### Formsets: at most 1000 rows

`total_forms` / `parse_formset` return `FormSetError::TooManyForms` above
`formset::MAX_FORMS`. `FormSetError` is `#[non_exhaustive]`: add a `_ =>` arm to matches.

## 0.59.8

### Admin audit log is permission-gated

**Breaking:** grant `audit.view` (read) or `audit.delete` (cleanup) to non-superusers
who used the feed; `auto_create_permissions_pool` seeds both codenames.

### Tenant admin requests carry `AdminSession`

**Breaking:** tenant-admin non-superusers get 403 on translation edits. Custom views
reading `Extension<AdminSession>` now see the tenant user instead of nothing.

### Queryset hooks apply beyond the list

**Breaking:** a `register_admin_queryset!` hook now also limits by-pk pages, actions,
autocomplete, facets and inline child rows; rows it filters out are 404 there, and
skipped by actions.

### Hidden admin fields are not written

**Breaking:** an admin create now omits `editable = false` fields and fields outside
`fieldsets`, so a NOT NULL one needs a `default`, as `readonly_fields` already did.
A natural (non-auto) primary key left out of `fieldsets` can no longer be set on create.

### `count()` respects `limit`, `offset`, `distinct` and `union`

`qs.limit(10).count()` now returns at most 10. `CountQuery` and `AggregateQuery` gain a
public `source` field; build them with `new`, `CountQuery::from_select` or `AggregateQuery::over_select`.

### `Sum` over float and decimal columns

It now decodes as `f64` (float) or `Decimal` (decimal), not `i64`; `sum::<i64>` on such a column fails.

### `bulk_insert_pool` joins an outer `atomic()`

Inside `atomic()` on the same pool it now runs in that transaction, whatever its size.
Calling it while holding the block's `AtomicTx` guard returns `NestedAtomic`; drop the guard first.

### `QueryError::RelationPathTooDeep`

New variant: a relation span or `select_related` path longer than 6 hops is refused.

## 0.59.7

### `JwtBackend` tokens need a `tenant` claim (#1848)

**Breaking:** under `require_auth` a token from `JwtBackend::issue` (no tenant) is refused.
Mint with `issue_for_tenant(user_id, slug)` or the `JwtAuth` login instead.

### Single-use auth links need a storing cache (#1853)

**Breaking:** `verify_single_use` and `confirm_password_reset_single_use*` refuse every
link on a `NullCache`. A custom cache should override `add` atomically.

### JWT refresh: new `Config` field, old refresh tokens refused (#1854)

**Breaking:** `auth_routes::Config` gains `refresh_absolute_ttl_secs` (must be > 0, else
`JwtAuth::new` panics) and `refresh_reuse_grace_secs`; exhaustive literals need them or
`..Config::default()`. Every refresh token issued before the upgrade gets one 401, so all
users log in again once. `pwf`, `sat`, `fam` are router claims; a hook returning `kind` fails login.

### `PgJobQueue` counts attempts at pickup

`rustango_jobs.attempt` now includes the running attempt. Keep the
`reclaim_stuck_jobs_pool` threshold well above `heartbeat_interval` (10 s by default).

### ViewSet `fields()` limits writes (breaking)

A body key outside `fields()` is now ignored on create and update, so a required column
left out of `fields()` fails the insert. With `OwnedBy`, a client can no longer set the
owner, and an unauthenticated create or update is `403`. A custom `ViewSetFilter` that
scopes by owner should also implement `write_pins`.

### `?ordering=` with a serializer

Without `ordering_fields`, only the fields the serializer renders are sortable.
`readable_source_fields()` defaults to empty, so a ViewSet on a hand-written
`ModelSerializer` ignores `?ordering=` until the impl overrides it or the ViewSet
sets `ordering_fields`.

### `ApiKeyError` and `HasherError` gain `Busy`

Both are now `#[non_exhaustive]`; add a `_` arm. From async code use
`api_keys::{generate_key,hash_secret,verify_key}_async` and `PasswordHasherChain::{hash,verify}_async`.

### HMAC signing takes the host

`sign_request` and `sign_now` take a `host` argument after `method`, and every signature
changes. Services sharing a key, or behind a proxy that rewrites `Host`, set
`HmacAuthLayer::host`; it panics on an empty or invalid host.

### MySQL: `Uuid` is hyphenated text

The ORM now writes and reads a `Uuid` as the 36-character text its `CHAR(36)` column
holds. A hand-made `BINARY(16)` UUID column no longer works; make it `CHAR(36)`.
On MySQL, `ForeignKey<T, K>` and `Auto<T>` now decode through `FlatScalar`, so `K` / `T`
must be one of its types.

### MySQL: unbounded `String` is `LONGTEXT`

New tables get `LONGTEXT`; migrations do not change existing `TEXT` columns. To lift
the 64 KiB cap there, run `ALTER TABLE t MODIFY col LONGTEXT NOT NULL` for each
`DATA_TYPE = 'text'` column in `information_schema.COLUMNS`. `MODIFY` resets what it
omits: repeat the column's nullability, default and any `COLLATE`.

### MySQL: `check --deploy` warns on a `_ci` or `_bin` database collation

No schema change. A stock MySQL database (`utf8mb4_0900_ai_ci`) now gets a warning;
use `utf8mb4_0900_as_cs` to compare text like PostgreSQL and SQLite.

## 0.59.6

### Outbound calls ignore `HTTPS_PROXY`

Webhook deliveries with `allow_private_targets(true)` no longer read `HTTP(S)_PROXY`,
like every other checked call. Set `RUSTANGO_OUTBOUND_PROXY` instead.

### Two tenant contexts on one request

One is used for everything, picked by a fixed type order, not mount order: `TenantContext`
Postgres, SQLite, MySQL, then `DatabaseTenantContext` in the same order. An extractor for
another backend now gets `MissingContext` instead of resolving from its own context.

### `HmacAuthLayer::nonce_store` uses `Cache::add`

A custom cache used as the nonce store should override `add` atomically; the default
is still `exists` then `set`.

## 0.59.5

### `Cache::stores_nothing`

New provided method, `true` only on `NullCache`. A wrapper cache should forward it,
like `is_process_local`, or a lockout behind it is not flagged.

### Wrong enrollment codes count toward the admin lockout

Failed TOTP confirms on `/account/totp` add to the same per-user lock as failed logins.

### FileCache keeps lock files in its directory

`FileCache` now creates up to 256 `.lock-XX` files next to its entries. `clear`
leaves them; don't count directory files as entries. A write that waits over 5 s
for a lock now fails. Where the filesystem has no file locks, writes run unlocked
after one `rustango::cache` warning.

### OAuth2 responses are capped at 1 MiB

An IdP discovery, token or userinfo body over 1 MiB is now an error.

### Cloud-metadata addresses are always refused

SSO and Slack calls refuse cloud-metadata addresses even when `RUSTANGO_OUTBOUND_ALLOW`
names the host or a CIDR that covers them.

### ViewSet create writes audit rows

On an audited model, ViewSet `POST` (single and bulk) now writes a `create` audit
row per row. A single create on such a model now runs in a transaction.
If the audit row can't be written, or the generated PK can't be read back, the
create rolls back and answers `500`. A ViewSet write failure that is not a database
rejection (bulk create included) is now a logged `500` with an opaque body, not `400`.

### `BulkAction` takes a `PkSet` (breaking)

`run(&self, pks: &PkSet, pool)` replaces `run(&self, table, &[i64], pool)`. Build
keys with `PkSet::new(M::SCHEMA, ids)` or `PkSet::parse(M::SCHEMA, raw)`; a key
of the wrong type is `BulkActionError::InvalidPk` (new variant). `restore_selected`
now counts only deleted rows on every model.
More than `PkSet::MAX_KEYS` (10 000) keys is also `InvalidPk`; split larger selections.

### Unauthenticated MCP routers answer `GET` with `405`

`mcp::router` and `mcp::tenant_router` have no SSE stream now; it was always a `500`.
Use an authed router for notifications.

### `AccessLogLayer::trust_proxy_headers` is now `use_real_ip`

Rename the field and the setter call. The old setter still works but warns.

## 0.59.4

### One access-log line per operator-console request

Behind `server::Builder` with observability, console requests log once, from your
configured layer; `next` is now redacted in all its lines and spans.

### `pluck_pairs` takes `FlatScalar` (breaking)

`K` and `V` must be flat scalars, as for `pluck`: `i8`–`i64`, floats, `bool`,
`String`, `Vec<u8>`, `Uuid`, `serde_json::Value`, `sqlx::types::Json<T>`, chrono
types, `u8`–`u64` without `postgres` and `Decimal` without `sqlite`. Use
`Option<T>` for a nullable column; a bare `T` now errors on NULL on SQLite too.

### Schema-driven writes on audited models are audited

ViewSet, template-view, `soft_delete` and `bulk_actions` writes on an audited
model now lock the rows and write audit rows in one transaction. Soft delete
and restore are recorded as `soft_delete` and `restore`, as on the typed path.
`soft_delete::restore` now returns 0 for a row that is not deleted, and the
audited `restore_selected` counts only deleted rows.

### Custom admin actions run object-permission hooks

**Breaking:** a `register_action` action now gets `403` when your `change`
hook, or a hook registered under the action's name, refuses any selected row.

## 0.59.3

### Flat projections take `FlatScalar` (breaking)

`pluck::<U>`, `pks::<U>`, `value::<U>` and `values_list_flat(..).fetch::<U>`
accept built-in scalars (integers, floats, `bool`, `String`, `Vec<u8>`,
`Uuid`, JSON, chrono types) and `Option` of them. Pluck the inner type
and wrap it for a newtype; use `Option<T>` for a nullable column, which
now errors into a bare `T` on SQLite too.

### Warnings for per-process login state

The first login logs a warning, and `check --deploy` adds a note, while
account lockout uses an in-memory or file cache; on more than one replica
install a shared cache with `account_lockout::configure_shared(Lockout::new(cache))`. For JWT logout,
set `auth_routes::Config::jti_store`. A custom `Cache` that keeps data in
process memory should override `is_process_local` to return `true`.

### Pruning audited models

`prune_all` on an audited model now reads and locks the rows and writes one
audit row each, in one transaction; a model without a primary key errors.

### Admin bulk actions run object-permission hooks

A bulk `delete_selected` / `restore_selected` that includes a row your
`register_admin_object_permission!` hook refuses now gets `403` and writes nothing.

### Idempotency: concurrent retries get 409

A request whose `Idempotency-Key` is still running gets `409` with
`Retry-After: 1`; clients should retry. Handlers that run over 60 s need
`IdempotencyLayer::lock_ttl`. A broken response stream now answers `500`.
The marker is renewed every `lock_ttl / 2`, so a long handler keeps its key.
## 0.59.2

### Feature graph (#1739)

`config` now enables `signals`. The request middleware (`cors`, `body_limit`, `security_headers`, …) now comes with `manage` or `admin`.
## 0.59.1

### Tenant routers for a non-default backend

With several backends compiled in, the default `Tenant` is Postgres. Mount
the `*_for::<sqlx::Sqlite>` (or `MySql`) variant for a SQLite or MySQL
`TenantContext`: `mcp::tenant_router_authed_for`,
`mcp::secure_tenant_router_from_settings_for`,
`member_auth::member_sso_router_for`.

## 0.59.0

### Bulk writes on audited models write audit rows

On audited models the bulk shortcuts now lock and read the affected rows
first and write one audit row each (#1747); expect one extra SELECT per
500 rows. `audit::emit_many` now takes an `Acquire` (`&PgPool`,
`&mut PgConnection`) instead of any `Executor`, so it can split large batches.
Audited non-`Auto` `bulk_insert_on` now takes `&mut PgConnection`, like
the other audited `_on` methods. On audited models these now return
`ExecError::AuditUnsupported`: `bulk_upsert_pool`,
`bulk_insert_or_ignore_pool`, `QuerySet::delete_on` / `execute_on`, and
a bulk update that sets the primary key. `ExecError` gains that variant.

### Outbound calls refuse private addresses

Slack `webhook_callback` and OAuth2/OIDC calls now refuse loopback,
private and metadata targets. For an IdP on your own network list it in
`RUSTANGO_OUTBOUND_ALLOW=10.0.5.0/24,idp.internal` (hosts and CIDRs).
Webhook delivery ignores that list; use `allow_private_targets(true)`.

`OAuth2Provider::http` is removed: set a root CA or mTLS identity with
`with_client_config(|b| ...)` or `from_discovery_with`. Build providers
with `new` or a preset; struct literals no longer compile. These calls
connect directly and cannot use an egress proxy.

### Templates escape whatever their name

Templates built with `html_tera*` and `EmailRenderer` HTML bodies now
escape `.tera`, `.j2` and suffix-less templates too; output that relied on
raw values needs `| safe`. `EmailRenderer::tera_mut()` is replaced by
`configure(|tera| ...)`, which changes both engines; `tera()` returns the
HTML engine.

### TOTP re-enroll asks for a current code

`POST /account/totp` with `reset=1` now needs `totp_code` from the current device (#1776).
Custom `totp_enroll.html` overrides must add that field to the re-enroll form.

### An admin TOTP re-enroll keeps the old device until confirmed

`rustango_admin_totp` gains a nullable `pending_secret_base32` column
(#1756); `totp_store::ensure_table` adds it. `AdminTotp` literals need
the new field. `start_enrollment` on a confirmed device no longer drops it;
`confirm` promotes the pending secret, and a successful `redeem_code` clears it.

## 0.58.1

### Forwarded IPs need `RealIpLayer::trust_proxies`

The ViewSet throttle, auth signals and `AccessLogLayer::trust_proxy_headers`
now read only `TrustedRealIp` (else the socket). Behind a proxy, mount
`RealIpLayer` with `.trust_proxies([...])`, or every client shares one
ViewSet bucket. With `server::Builder`, pass it to `.real_ip(layer)`.
Replace `meta_from_headers(&h, p)` with
`meta_from_parts(&extensions, &h, p)`; it needs the `admin` feature, and
without it you build `AuthRequestMeta` yourself.

### `verify_raw_agent_credential` returns a `Result`

It is now `Result<Option<McpAgent>, AgentError>`: `Ok(None)` is a
refused key, `Err(AgentError::Tenancy(TenancyError::Busy))` means 503.

### SQLite NULLs are `null` in JSON and `values_dict`

Code that read `0` / `false` / `""` for a NULL SQLite cell now gets `null` / `SqlValue::Null`.

### Admin password widget and derived-field hooks

A `formfield_overrides = "col: password"` column is now never echoed: forms
render it empty, list and detail show only "set", and an empty edit keeps the
stored value. `admin::derived_fields::DeriveFn` is now async and fallible:
return `Box::pin(async move { …; Ok(()) })`; an `Err` is shown on the form.

### Re-save SSO provider secrets created in the admin

Before this release the admin stored an SSO provider's `client_secret` in
plaintext, which no longer decrypts. Re-save each admin-created provider's
secret after upgrading.

### MySQL cache keys compare exactly

`DatabaseCache` now creates `cache_key` as `VARBINARY(255)` on MySQL (#1757).
`ensure_table` does not change an existing table; run once per cache table:
`ALTER TABLE rustango_cache MODIFY cache_key VARBINARY(255) NOT NULL;`

## 0.58.0

### Bare admin logout needs a CSRF token

A custom form posting to the bare admin `/logout` must send `_csrf`
(or `X-CSRF-Token`); without it the POST gets 403.

### ViewSet and template views hide scoped-out rows

A model with a `global_scope` served through `ViewSet` or the template
views now hides the scoped-out rows there too, and a PK request for one
is a 404 (#1746). An endpoint that must reach them should use
`Model::objects().without_global_scopes()` in its own handler. A
ViewSet PUT/PATCH that moves its row out of a scope or filter backend
answers `204 No Content`; a create whose row lands outside answers
`201` with no body (`null` at that index in a bulk create).

### SSO signs in by link, not by email

Existing SSO users are refused until they are linked. Run
`makemigrations` + `migrate`: it adds `allow_email_link` to
`rustango_sso_providers` / `rustango_shared_sso_providers` and creates
`rustango_sso_links` (until then email linking reads as off and SSO is
refused). Then either turn on `allow_email_link` (a normal user is linked
on the next login; for a shared provider it applies to every tenant), or
have a superuser add an `SsoLink` row. Superusers, staff and every
bare-admin account need the row: `provider_source` `tenant`/`shared`/
`admin`, `provider_id` the provider row id, `issuer` `kind` or
`kind|issuer_url` without a trailing slash, `subject`, `user_id`; the
admin computes `key_sha256`. The `sso refused` log
line carries `provider_id`, `issuer` and `subject`. Only superusers can
now add, change or delete `SsoProvider` and `SsoLink` rows in the admin.
A read-only operator console can no longer change shared providers.
(Pre-release soak databases built from an earlier 0.58.0 draft have a
`subject_sha256` column instead of `key_sha256`: drop and re-migrate
`rustango_sso_links`. Released versions never had it.)
`find_or_provision_member(pool, email, profile, auto)` is now
`(pool, &ProviderKey, allow_email_link, profile, auto)` and returns
`MemberSignIn`: map `NotLinked` (an existing account, not linkable by
email) apart from `NoAccount`, or every existing member looks "closed".

### Bounded update/delete; `atomic()` hands out a lockable `AtomicTx`

`update()` / `delete()` now honour `limit`, `offset` and `order_by`
(#1666); a queryset that relied on them being ignored now touches fewer
rows. With a composite or missing PK, or after `union()`, a bounded one
returns `QueryError::BoundedDmlUnsupported`. The `atomic` closure now
gets `&AtomicTx`, not `&mut PoolTx`: write `insert_tx(&mut *tx.lock().await?, &q)`.
A nested `atomic(&pool, …)` on the same pool is now a savepoint on the
outer transaction, and its `on_commit` callbacks wait for the outermost
commit. Drop the `TxGuard` before nesting, or get `ExecError::NestedAtomic`.

Nested writes that used to survive an outer rollback (an audit row, say)
are now rolled back with it, silently. For an independent commit, use a
different pool or `tokio::spawn`. Nesting is per pool object: pass the
request's pool down instead of looking it up again. On MySQL before
8.0.21 and MariaDB before 11.1 a bounded update/delete may scan the whole
table. On MySQL, DDL / `TRUNCATE` / `LOCK TABLES` inside `atomic` commit
implicitly: `atomic` returns `ExecError::AtomicEndedEarly` with writes
already committed, so a retry can write twice. On MySQL and SQLite a
failed statement undoes only itself; if the closure ignores it, the rest
commits (PG aborts the whole transaction).

### Admin TOTP codes are single use

`rustango_admin_totp` gains a nullable `last_used_step` column (#1672).
`totp_store::ensure_table`, or the first code accepted after the upgrade,
adds it to an existing table. `AdminTotp` literals need the new field. A
code that already signed in is refused, so users wait for the next one.
`Lockout::counter_ttl` is now a fixed window from the first failure. The
lockout cache keys changed, so failure counts in progress at the
upgrade start again from zero; active locks are kept.

### Page cache keys include the tenant

Page cache keys now include the tenant (#1674), so cached pages miss
once after upgrade.

### The page cache stops caching outside the tenancy layer

Under `tenancy`, a `CachePageLayer` that cannot see the tenant context
no longer caches. Mount it on a router passed to the server builder,
or add `.tenant_agnostic(true)` for routes that are the same for every
tenant. A CDN in front must vary on the tenant header itself.

### Long database cache keys change stored form

`DatabaseCache` keys over 255 bytes, or ending in `#` plus 64 hex, are
now stored hashed, so those entries miss once. Run `cache.clear()`
after upgrading to drop the old rows.

### The trusted client IP is the rightmost untrusted hop

Behind `trust_proxies`, `TrustedRealIp` and `RealIp` are now the
rightmost hop that is not a trusted proxy (#1673). List every proxy hop
(CDN egress, load balancer, nginx) in `trust_proxies`, or the client IP
will be one of your proxies. If your proxy sets `X-Real-IP`,
`CF-Connecting-IP` or `Forwarded` instead of appending to XFF, name
that strategy; `Auto` behind a trusted proxy reads only XFF.
`BodyLimitLayer` now also limits bodies without `Content-Length`; over
the limit a body extractor answers axum's plain 413.

### Model shortcuts respect global scopes

`Model::sum/avg/min/max/destroy/delete_where` now apply global scopes
(#1675); to act on every row use `Model::objects().without_global_scopes()`.
`delete_where` type-checks its value like `update_where`
(`QueryError::TypeMismatch`). `audit::insert_one_with_audit` takes
`(pool, &query, &mut model, |m| entry)` and sets the PK on `model`. The
hidden `Model::__aggregate_one_pool` and
`sql::model_shortcuts::aggregate_one_pool` are removed.

### Logins are rate limited; lockout keys on the username

A locked or throttled login answers `429` with `Retry-After` (#1609);
it used to re-render the form. Lockout counts the submitted username,
not the user id. Behind a reverse proxy set `RealIpLayer::trust_proxies`,
or every client shares one per-IP bucket (20 a minute). The `admin`
feature now enables `cache`. `passwords::verify_dummy_async` and
`tenancy::password::verify_dummy_async` return `Result`; handle `Busy`
as on the known-user path. New variants: `PasswordError::Busy`,
`TenancyError::Busy`, `tenancy::auth_backends::AuthError::Refused`.
`LoginThrottle::begin` takes a `&LoginScope`; `LoginThrottle::account`
is gone (use `LoginScope::TenantBasic`); call
`LoginAttempt::resolve(stored_username)` after the user lookup.
`login_throttle::configure_shared`, `account_lockout::configure_shared`
and `passwords::configure_hash_wait` now win over `[auth]` values in
either order. `login_ip_limit` and `login_global_limit` count failed
logins only; the global limit applies per scope. `ModelBackend` and
`ApiKeyBackend` refuse without a `TenantSlug`.

### Sessions carry a password fingerprint

Bare-admin, tenant, member and operator sessions sign out once after
the upgrade (#1338). `TenantSessionPayload::new`,
`tenancy::session::SessionPayload::new` and `MemberSessionPayload::new`
take a `PasswordFingerprint`
(`PasswordFingerprint::of(&secret, &user.password_hash)`);
`HandoffPayload::new` and `TenantSessionPayload::impersonation` take the
operator's. `member_auth::mint_cookie` takes `&User` instead of `uid`
and `password_hash`. `TestClient::force_login_tenant_user` and
`force_login_operator` take `&User` / `&Operator`. `SessionPayload` is
no longer `Copy`.

### Idempotency keys stored before the upgrade are not replayed

The key format changed (#1668). Add your auth layer after
`.idempotency(..)` so the caller is resolved first. A keyed request
with a body over `body_cap` (4 MiB by default) now gets `413`, with or
without `Content-Length`; raise `body_cap` for large uploads.

### `template_views` POSTs need the CSRF token; `urlize` escapes

`template_views` POST routes return 403 without a token (#1669): put
`{{ csrf_input | safe }}` in every form. The feature now enables `csrf`.
`urlize` escapes its input, so stop passing it pre-escaped text or `&`
shows as `&amp;amp;`.

### Webhooks to private addresses are dead-lettered

Receivers on localhost, private or link-local addresses (tests,
intranet) now fail unless the subscription calls
`.allow_private_targets(true)` (#1670). Delivery ignores
`HTTP(S)_PROXY`. `WebhookEvent` gained a public field,
`allow_private_targets`; a hand-built `WebhookEvent { .. }` must set it.

### Admin inline helpers are removed

`admin::inlines::apply_post` and `apply_post_generic` wrote child rows
with no permission check (#1667). The admin's parent update applies
inlines itself; there is no public replacement.

### Check schema-mode tenants for FKs into `public`

Tenants created before #1645 may have a framework FK into `public`. This
lists them (your own cross-schema FKs are left out):

```sql
SELECT n.nspname, s.relname, c.conname
FROM pg_constraint c
JOIN pg_class s ON s.oid = c.conrelid
JOIN pg_namespace n ON n.oid = s.relnamespace
JOIN pg_class t ON t.oid = c.confrelid
JOIN pg_namespace tn ON tn.oid = t.relnamespace
WHERE c.contype = 'f' AND n.nspname <> 'public' AND tn.nspname = 'public'
  AND s.relname IN ('rustango_api_keys', 'rustango_role_permissions',
                    'rustango_user_roles', 'rustango_user_permissions');
```

Drop each one (`ALTER TABLE "<schema>"."<table>" DROP CONSTRAINT "<name>"`).
Then `manage seed-permissions --slug <slug>` re-creates them inside the
tenant, the `rustango_api_keys` one included since 0.60.1 (#1731).

### Tenant admin and operator console POSTs need the CSRF token

Every POST to the tenant admin (#1713) and the operator console (#1710)
now needs the `rustango_csrf` cookie echoed as `_csrf` (form) or
`X-CSRF-Token` (header), and a same-host `Origin`. Browsers get this
from the rendered forms. A script or test that posts directly gets
`403`: GET a page first to receive the cookie, then send it back.

### Tenancy: `allowed_hosts` and the HTTPS redirect now cover `/health`

Under `Cli::tenancy()` they now wrap every route (#1700). A load
balancer that probes `/health` by IP needs that host in
`allowed_hosts`, and `/health` in `secure_redirect_exempt` if it
probes over plain HTTP. The single-tenant server already worked so.

### Login returns 403 behind a proxy that rewrites Host

The admin and tenant logins now require `Origin` to match `Host`
(#1695); `csrf_trusted_origins` does not apply. Forward the original
`Host` from the proxy. A custom handler calling `verify_form_token`
gets the same check.

### `strict` headers preset: `Referrer-Policy: same-origin`

Was `no-referrer`, which makes browsers send `Origin: null` on every
POST, so forms were refused (#1695). If you need `no-referrer`, set it
per response on pages without forms.

### `shortcuts::redirect_to_login` is removed

Its arguments ran the other way round from the one that stays (#1663):

```rust
// before: shortcuts::redirect_to_login(next, "/login")
rustango::auth_decorators::redirect_to_login("/login", "next", next)
```

### Query IR structs are `#[non_exhaustive]`

`Filter`, `Assignment`, `SelectQuery`, `InsertQuery`, `BulkInsertQuery`,
`UpdateQuery`, `BulkUpdateQuery`, `DeleteQuery`, `CountQuery` and
`AggregateQuery` (#1661). A struct literal outside the crate, including
`..SelectQuery::new(m)`, now fails with `E0639`; use `X::new(..)`:

```rust
let f = Filter::new("status", Op::Eq, "draft");
let q = InsertQuery::new(Post::SCHEMA, cols, vals).returning(vec!["id"]);
let mut s = SelectQuery::new(Post::SCHEMA).where_clause(f.into());
s.limit = Some(10);
```

A destructuring pattern needs `..` (`let Filter { column, .. } = f`), or
it fails with `E0638`. Reading and assigning fields still works. Code
that only uses the `QuerySet` API or `#[derive(Model)]` is unaffected.
`OrderClause`, `Join` and the other clause structs are not changed yet.

### Schema structs are `#[non_exhaustive]`

`FieldSchema`, `ModelSchema`, `AdminConfig`, `IndexSchema`,
`GlobalScope`, `Fieldset`, `PrepopulatedField`, the relation and
constraint structs, and `Relation::Fk` / `Relation::O2O` (#1661). A hand-built schema now fails with `E0639`. Start from `new`
(or `AdminConfig::DEFAULT`) and assign fields:

```rust
const ID: FieldSchema = {
    let mut f = FieldSchema::new("id", "id", FieldType::I64);
    f.primary_key = true;
    f
};
let rel = Relation::fk("user", "id");
```

A pattern on a variant needs `..` (`Relation::Fk { to, on, .. }`), or
it fails with `E0638`.
`SqlError` and `ExecError` are also `#[non_exhaustive]`; add a `_ =>`
arm. `#[derive(Model)]` users are unaffected.

### `migrate` refuses a callback migration without `"atomic": false`

Any migration file with a `{"callback": …}` op now needs
`"atomic": false`, including files already applied (#1626). Add it;
the ledger stores only names, so editing an applied file is safe.
Embedded migrations need a rebuild.

`atomic: false` means a failed callback does not roll back the schema
op before it. To keep that, split the file: the schema op in one
migration, the callback alone in the next.

### `rustango::core` enums are `#[non_exhaustive]`

`SqlValue`, `FieldType`, `Op`, `WhereExpr`, `Expr`, `Relation`,
`OnDeleteAction`, `QueryError` and the other enums in `rustango::core`
(#1661). A match without a `_ =>` arm now fails with
`error[E0004]: non-exhaustive patterns`; add the arm. `Weight` and
`NullsOrder` stay exhaustive.

### Every framework JSON error is now an `ApiError` body

Only affects clients that parse error bodies (#1193). The shape is

```json
{"error": "not_found", "message": "not found", "status": 404}
```

`details` appears only when there is something in it.

| Was | Now |
|---|---|
| ViewSet `{"error": "<sentence>"}` | sentence in `message`; `error` is a code |
| Serializer `400` `{"title": [...]}` | **`422`**, `details.title`, `error: "validation_failed"` |
| Admin `{"error": "form", "detail": …}` | `400` `bad_request`, reason in `message` |
| Tenant / `Principal` rejections, plain text | JSON, same shape |
| `auth_routes` / `require_bearer` handler errors, plain text | JSON, same shape (#1684); axum's own body-parse rejections are unchanged |
| `limit_bytes`, `retry_after`, admin `table` / `pk` | under `details` |
| 5xx carrying the driver message | generic `message` unless `RUSTANGO_DISCLOSE_ERRORS`; cause logged at `rustango::error` |
| ViewSet create/update constraint `400` with driver text | `400`, generic `message` |

A `MaintenanceLayer` with a custom `.body(…)` is unchanged.

### `jwt_router` is gone: build one `JwtAuth`

The JWT config no longer lives in a process global (#1190).
`jwt_router(cfg)` becomes `JwtAuth::new(cfg).router()`:

```rust
let auth = JwtAuth::new(Config::default());
api.layer(middleware::from_fn_with_state(auth.clone(), require_bearer))
    .merge(auth.router())
```

`auth_routes::verify_for_tenant(token, slug)` is now
`auth.verify_for_tenant(token, slug)`. Use the **same** `JwtAuth` for the
router and the middleware, or a logout will not revoke for the middleware.

### `MigrateError` is now `#[non_exhaustive]`

Only affects code that **matches exhaustively** on it. Add a `_ =>` arm:

```rust
match err {
    MigrateError::Driver(e) => …,
    MigrateError::Io(e) => …,
    _ => …,            // <- add this
}
```

Anything that only propagates the error, or formats it with `{}` / `?`,
is unaffected — which is most code.

The marker went on together with a new variant, `PartiallyApplied`, so
that this is **one** break rather than two: every future variant is now
additive. See #1513, which wants the same treatment across the other
public error enums.

`PartiallyApplied` is raised when a migration fails on MySQL *after*
committing DDL. MySQL commits DDL immediately, so the transaction around
an `atomic: true` migration cannot undo it — the schema moves and the
ledger row is never written, and re-running then fails differently
because the work is already done. The error now names how much committed
and the way out (`manage migrate --fake <name>` once the schema
matches), which was previously folklore. A failure with no committed DDL
still surfaces as `Driver`, unchanged, because that one rolled back
cleanly and should simply be re-run.

---

## 0.57.7

> Published 2026-09-18.

The security pass. One change can break a working deployment, and it
does so at runtime rather than at build time — read the first row even
if you skip the rest.

### Breaking, and how to tell whether it reaches you

| Change | How to check |
|---|---|
| **`media_router` is deprecated and now refuses every request with `403`.** Build the router with `media_router_with(manager, authorizer)` and supply a `MediaAuthorizer`. | Grep for `media_router(`. You get a **deprecation warning, not an error** — `cargo build` still succeeds, so a noisy build carries this to production, where the symptom is every media route answering 403. This is deliberate: the constructor used to mount 16 routes that took no authentication, authorization or tenant extractor at all, so the alternative was leaving an open bucket open. |

**The shortest fix, with the `tenancy` feature on**, is the shipped
policy — reach for it before writing a trait impl:

```rust
use rustango::media::router::{media_router_with, MediaPerms};

let app = axum::Router::new()
    .nest("/media", media_router_with(manager, MediaPerms::new(pool)));
```

`MediaPerms` checks the `{table}.{action}` permission codenames the
admin already uses: `rustango_media.view` to read a row or a listing,
`rustango_media.add` for an upload ticket,
`rustango_media_collections.add` / `rustango_media_tags.add` for the two
creates, `rustango_media.change` / `.delete` for the media row. Deleting
a collection needs **both** `rustango_media_collections.delete` and
`rustango_media.change`, because that route re-parents every media row
underneath it. Superusers skip the check.

Mount it inside `require_auth` — that middleware is what injects the
`AuthenticatedUser` it reads. Without it every request is a `401`, which
is the symptom naming its own cause.

Not `optional_auth`: it compiles and then 401s anyway, because
`MediaPerms` has no anonymous path. If what you wanted was a **public
page** showing an uploaded image, this router is the wrong tool
entirely — render `manager.public_url(id).await?` from your own route.
`docs/files.md` has both delivery models.

Reading a collection's **contents** needs
`rustango_media_collections.view` *and* `rustango_media.view`, because
that route answers media rows with a presigned download URL each — it
is a media read that happens to be addressed by collection id.

Three things to know before you rely on it.

The codenames are seeded by `auto_create_permissions`, which runs during
provisioning and on migrate; an app upgrading into this can re-seed
without a migrate cycle with the `seed-permissions` manage command.

It is **table-level, not row-level**: `rustango_media.view` grants
reading *any* media row by id, so a multi-tenant deployment still scopes
rows in its own `MediaAuthorizer`. `MediaPerms` is the floor.

And **every registered disk is writable until you say otherwise**.
`disk` is caller-supplied on `POST /uploads/begin` and the
`StorageRegistry` is process-wide, so pool-per-tenant isolates the
database and *not* the object store — a bare `rustango_media.add` grant
mints a presigned `PUT` into any bucket the process knows about. A
codename cannot express "this disk", so the allow-list is a builder:

```rust
MediaPerms::new(pool).allow_disks(["user-uploads"])
```

Set it on any deployment with more than one disk. Prefixes *within* a
disk are still not expressible — for "your own prefix on a shared
bucket", implement `MediaAuthorizer`, which is handed `key_prefix`.

Write the trait impl when you need per-row decisions:

```rust
// before (0.57.6) — served anyone who could reach it
let app = axum::Router::new()
    .nest("/media", media_router(manager));

// after (0.57.7)
use rustango::media::router::{
    media_router_with, MediaAction, MediaAuthorizer, MediaDecision, MediaTarget,
};

struct MyPolicy;

#[rustango::media::async_trait]
impl MediaAuthorizer for MyPolicy {
    async fn authorize(
        &self,
        parts: &axum::http::request::Parts,
        action: MediaAction,
    ) -> MediaDecision {
        // No identity at all is 401, not 403.
        let Some(user) = current_user(parts) else {
            return MediaDecision::Unauthenticated;
        };
        let allowed = match action {
            MediaAction::Read(MediaTarget::Media(id)) => user.may_read_media(id).await,
            // Listings enumerate the whole library; NewUpload mints a
            // presigned PUT for a caller-chosen disk and key prefix.
            // Both are explicit decisions, not defaults.
            MediaAction::Read(MediaTarget::Listing) => user.may_browse_library(),
            MediaAction::Add(MediaTarget::NewUpload { disk, key_prefix, .. }) => {
                user.is_trusted_uploader()
                    && disk == "user-uploads"
                    && key_prefix.starts_with(&user.prefix())
            }
            MediaAction::Add(MediaTarget::NewCollection { .. }) => user.is_editor(),
            MediaAction::Add(MediaTarget::NewTag { .. }) => user.is_editor(),
            _ => false,
        };
        allowed.into()
    }
}

let app = axum::Router::new()
    .nest("/media", media_router_with(manager, MyPolicy));
```

End on `_ => false`. `MediaAction` and `MediaTarget` are
`#[non_exhaustive]`, so a route added later reaches your policy as a
variant you have not written an arm for — and should arrive denied.

`authorize` returns `MediaDecision`, not `bool`. `false.into()` is
`Forbidden`, which is exactly the old behaviour, so a policy that
already computes a boolean only needs `.into()`. Return
`MediaDecision::Unauthenticated` where there is **no principal at all**
— the client is then told `401` so a token client refreshes rather than
treating the refusal as final. A signed-in user who lacks the permission
stays `Forbidden`.

`NewUpload` carries what the caller **asked for** — `disk`,
`key_prefix`, `collection_id`, `uploaded_by_id` — read out of the
request body before the handler runs, so the grant can be "this disk,
under your own prefix" rather than "anywhere in any bucket, attributed
to anyone". They are unvalidated caller input, not facts; a body that
does not parse arrives as empty strings and `None` rather than a `400`,
because authorization is decided before validation is. Match it with a
trailing `..` (`MediaTarget::NewUpload { disk, .. }`) — the variant
stays `#[non_exhaustive]` so more of the body can be surfaced later
without breaking your policy.

The gate buffers that one body, capped at 16 KiB; nothing legitimate
sends an upload-ticket JSON larger than that, and a request that does is
refused. No other route's body is read.

`NewCollection` and `NewTag` are empty struct variants of the same
shape, for `POST /collections` and `POST /tags`. Those two used to
arrive as the same `Add(Listing)`, so "may label things" also granted
"may create folders" — and collections nest, so it granted a foothold
under someone else's tree. `Listing` now means a read.

`DELETE /collections/{id}` arrives as
`Delete(MediaTarget::CollectionSubtree(id))`, **not**
`Delete(MediaTarget::Collection(id))` — so an arm written for the
latter does not grant it, and the route answers 403 until you add the
subtree arm. That is the intended reading: the route soft-deletes every
descendant collection and orphans the media at every level, and the
nesting is not the deleting caller's to control, since `POST
/collections` takes `parent_id` in the body. Grant it where a caller
owning the root may take the whole tree, and keep it on `_ => false`
where they may not.

The router needs the **`admin`** feature as well as `media`, and
`media_router` is **removed in 0.59.0** — the deprecation is not
open-ended.

### Not breaking, but your clients will notice

- **`DELETE /collections/{id}` now takes the whole subtree.** In 0.57.6
  it orphaned the media in that one collection and soft-deleted that one
  row; children were left pointing at a deleted parent, which made
  `collection_path` on the subtree a permanent error. Fixing that made
  the route recursive. If anything in your app deletes a collection that
  has children, its blast radius changed — check that before upgrading,
  not after.
- **`GET /collections/{id}/contents` caps at 100 rows.** It was
  unbounded. `?limit=` is clamped to `1..=1000`, so a client that used
  to receive a whole large collection in one response now receives a
  page, with nothing in the body saying there is more. Page with
  `?limit=` and `?offset=`.
- **`popular_tags` no longer counts soft-deleted media.** `GET
  /tags/popular` and `GET /tags` both serve it, so their numbers drop on
  upgrade. The new numbers are the correct ones — the old ones
  contradicted `GET /tags/{slug}/media` — but a dashboard tracking them
  will show a step change.

### Not breaking, worth knowing

- `url_codec::percent_decode_path` is new: `%XX` only, `+` left
  literal, for comparing a path segment against what a router decoded.
  `url_decode` keeps form semantics (`+` → space) and is unchanged for
  that use.
- Both decoders stopped treating a **signed** hex pair as an escape.
  `%+5` used to decode to byte `0x05`, because `u8::from_str_radix`
  accepts a leading sign. Only affects malformed input.
- `MediaManager::purge` now **fails** when the storage object cannot be
  deleted, instead of deleting the row and returning `Ok(())`. If your
  scheduled `purge_orphans` starts returning an error, it is reporting a
  storage failure it was previously hiding — check the `warn` lines,
  which name the disk and key. The rows it could not purge stay
  soft-deleted and are retried on the next sweep; the rest of the sweep
  still runs. A disk missing from the `StorageRegistry` is now
  `MediaError::UnknownDisk` rather than a silent skip.
- `rustango::storage::async_trait` is re-exported, so implementing the
  public `Storage` trait no longer needs `async-trait` in your own
  `Cargo.toml`. The `media::async_trait` re-export is unchanged; it sits
  behind the `admin` feature, which a crate implementing only `Storage`
  may not have on.

### `on_delete` now reaches the database — on **new** databases only

Every `#[rustango(fk = "…", on_delete = "…")]` was being discarded when
a schema snapshot was built, and system migrations render *from*
snapshots, so the clause reached no database at all. A declared
`cascade` arrived as `NO ACTION`, which does not merely fail to cascade
— it makes the parent delete a hard refusal (`ERROR 1451` on MySQL).

**What you need to know about upgrading:**

| | |
|---|---|
| A **new** database, migrated from nothing | gets the correct `ON DELETE`. Nothing to do. |
| An **existing** database | keeps the constraints it already has. `migrate` reports `nothing to migrate` and writes no file — correctly, because a changed `on_delete` is not a schema operation this release can emit. |

So `migrate` exiting `0` after the upgrade does **not** mean your
constraints were corrected. If you rely on a declared `cascade` — and
you may not have noticed you did, because it has never worked — the
constraint has to be rewritten by hand:

```sql
-- PostgreSQL / MySQL. Check first:
--   PG:    SELECT conname, confdeltype FROM pg_constraint WHERE contype='f';
--          'a' = NO ACTION, 'c' = CASCADE, 'n' = SET NULL
--   MySQL: SELECT constraint_name, delete_rule
--            FROM information_schema.referential_constraints;
ALTER TABLE child DROP CONSTRAINT child_parent_id_fkey;
ALTER TABLE child ADD CONSTRAINT child_parent_id_fkey
  FOREIGN KEY (parent_id) REFERENCES parent (id) ON DELETE CASCADE;
```

SQLite has no `ALTER TABLE … DROP CONSTRAINT`, so correcting one there
means rebuilding the table.

This affects apps that never touched media: **eleven framework foreign
keys declare `cascade`, ten of them in `tenancy`** (roles, permissions,
agent skills), and `fold_in_framework_tables` puts them in every
project's snapshot.

### `ON DELETE SET NULL` can now fail your deploy on MySQL

Because the clause is finally emitted, a model declaring
`on_delete = "set_null"` on a **non-nullable** column now produces DDL
MySQL rejects:

> **`ERROR 1830 (HY000): Column 'x' cannot be NOT NULL: needed in a
> foreign key constraint 'y' SET NULL`**

Make the column `Option<…>`, or change the action. PostgreSQL and SQLite
accept the DDL and fail at delete time instead, which is worse — so this
is the loud one.

## 0.57.6

> Published. `rustango = "0.57.6"` resolves.

### Breaking, and how to tell whether it reaches you

| Change | How to check |
|---|---|
| **The access log's field names are now OpenTelemetry conventions.** `method` → `http.request.method`, `path` → `url.path`, `status` → `http.response.status_code`, `ip` → `client.address`. `url.path` is the path alone; the query moved to `url.query`. | Grep your dashboards, alerts and collector mappings — not your code. This breaks **log consumers**, and nothing in your build will tell you. |
| **`duration_ms` is `f64` microseconds, not `u64` milliseconds.** | Elasticsearch/OpenSearch rejects a document whose field type conflicts with an established mapping. Update the mapping before the first line lands. |
| **`LoggingSettings`, `Format` and `Color` are `#[non_exhaustive]`.** | Struct literals stop compiling — **and so does `..Default::default()`**, which `#[non_exhaustive]` also forbids across crates. Build the default and assign: `let mut s = LoggingSettings::default(); s.level = …;` |
| **`Dialect` gained `drop_check_constraint_sql` / `drop_foreign_key_sql`.** | Only affects a downstream `impl Dialect`. Defaults `unimplemented!` rather than falling through to PostgreSQL's form, so you get a loud panic naming the method rather than invalid SQL. |
| **`RUSTANGO_SESSION_SECRET` must be base64 ≥32 bytes** (#1396). | See above. This one can stop a booting app. |
| Admin mutations require a CSRF token. | Only if you mount the rustango admin *and* have a `Method::POST` admin view or custom admin template. |
| `JwtBackend` needs `with_jti_store` for logout revocation. | Only if you use `jwt_router`. Session-signed API auth is unaffected. |
| `allow_any_origin()` + credentials no longer reflects the origin. | Only if you build CORS through that helper. |
| `db_dump_cmd` no longer takes a writer. | Rare; grep for it. |

### Behaviour changes that cost nothing to adopt

- **The request span and `X-Request-Id` now mount by default** on every
  serving path. Expect a new response header and span context on log
  lines. `[logging] access_log = false` turns off the *log line* only —
  the span and request id stay, because a service logging at the edge
  still wants trace context.
- **Query-string credentials are redacted** from both the access-log
  event and the span, using your configured `[audit]
  redact_query_params` plus defaults that now include the OAuth2/OIDC
  names (`code`, `client_secret`, `id_token`, `code_verifier`, `state`).
- **`confirm_password_reset_pool` stamps `password_changed_at`** and
  applies the real password policy. Only matters if you call it.
- **Migration DDL for `RENAME TO` / `RENAME COLUMN` / `DROP CONSTRAINT`
  is centralised on the dialect.** `quote_ident`'s default is unchanged,
  so PostgreSQL and SQLite output is byte-identical; MySQL is fixed
  (it previously received `"`-quoted identifiers and answered
  `ERROR 1064`).

### Worth adopting

`testkit::matrix` — `tri_dialect_test!`, `fresh_table::<M>`,
`Backend::pool()`, `by_dialect!`. It costs one line
(`rustango = { features = ["testkit"] }` as a dev-dependency) and
replaces hand-rolled per-dialect harnesses.

It is worth the change specifically if your suite has a test that gates
on a bespoke `MY_APP_TEST_PG_URL`-style variable and prints `skip:` when
it is unset. That shape reports `ok` while testing nothing.
`Backend::pool()` owns the policy in one place: **unset skips,
set-but-unreachable panics, set-to-the-wrong-engine panics.**

---

## Recording your own upgrade

The table in the version section is the valuable artefact, and it is
cheap to produce while you are already looking. Write the verdict for
every breaking change, including the ones that did not apply — "not
used, 0 references" is a finding. The next person upgrading past that
version starts from your table instead of re-deriving it.
