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

## 0.99.6

Most apps change nothing, but read the list. There is no migration.

- **URLs with spaces are refused.** `validate_url`, the `url` validator and url
  form fields no longer trim. Trim the input yourself if people paste spaces.
  A stored URL with a space fails when its row is saved again.
- **`[mail]` needs the `email` feature.** With the section filled, also by a
  `RUSTANGO__MAIL__*` variable, and the feature off, the app refuses to start.
  Turn the feature on or remove the section.
- **`MediaPerms` checks the tenant of the credential.** On a tenant's route an
  `AuthenticatedUser` without a `TenantSlug`, or with another tenant's, gets
  `403`, superusers too. `require_auth` sets both. If your own layer inserts the
  user, insert the tenant as well.
- **`MediaPerms` answers `503`** when the permissions cannot be read, not `403`.
- **`IdempotencyLayer` under a `SessionLayer`:** a response that starts, rotates or
  ends the session is not stored, so a retry runs the handler again. A handler
  that must not run twice should not do that in the same request. Writing to a
  session the client already has, such as a flash message, is still replayed.
- **JWKS:** while the identity provider is down, its last good keys work for up
  to 24 hours after they were fetched.
- **`sum_over` and `avg_over` change their value kind.** They give what `sum` and
  `avg` give. On PostgreSQL and MySQL, a windowed sum of an integer column was a
  `SqlValue::Decimal` and is now an `I64`, and a windowed average was a `Decimal`
  and is now an `F64`. On SQLite, a windowed sum of a decimal column was an `F64`
  and is now a `Decimal`. Change each `match` on these values. A windowed integer
  sum past `i64` is now an error, as a plain one is.
- **`min_over`, `max_over`, `first_value`, `last_value`, `lag` and `lead`** give
  the kind of their column. On SQLite, a decimal was an `F64`, a date, a time or a
  UUID a `String`, and a bool or an `i32` an `I64`. On MySQL, a UUID, a bool and an
  `i32` change in the same way.
- **Decimals in the audit log:** an update entry writes a `Decimal` at its declared
  scale, or without trailing zeros when it has none: `1.50` is logged as `1.5`,
  also on PostgreSQL.
- **`m2m_changed`** inside an `atomic` block now runs after the commit, and not
  at all after a rollback. A receiver no longer writes in the block's
  transaction. Outside a block nothing changes.
- **`Media::objects()` and `MediaCollection::objects()`** hide rows in the trash.
  Add `.with_trashed()` or `.only_trashed()` where your code reads them.
- **Deleting a file or folder in the admin** or through a ViewSet moves it to the
  trash; run `purge_orphans` to remove old files. The slug of a folder in the
  trash is taken until `create_collection` uses it again.
- **`ModelFormFor`** leaves out the fields of `register_admin_superuser_fields!`,
  such as `is_superuser`. Call `.acting_superuser(true)` when a superuser sends
  the form.
- **Library migrations on engine v2:** when a project made the library's tables on
  engine v1, `apply` records the files the tables already match. Tables that
  match no release are refused, with the difference.
- **The OpenAPI document describes error bodies.** A client generated from it gets new
  types. If the app answers errors as `ProblemDetails`, or in a format of its own, call
  `.openapi_error_format(..)` on each ViewSet you document, or the document names the
  wrong shape.
- **`Model::sole(..)`** stops at the second row, so `MultipleRowsReturned` says
  `count: 2` however many rows match.
- **Totals in `rustango-dynmodels`:** an `order_by` before the totals counts. Its
  column must be in the result, else the query is refused.

## 0.99.5

Most apps change nothing, but read the list. There is no migration.

- **New `[server]` keys:** `runtime`, `max_connections`,
  `header_read_timeout_secs`, `keep_alive_timeout_secs` and `compression_level`.
  Without them the server works as before. The environment variables still win.
- **`compression_level` needs the `compression` feature.** With the key set and
  the feature off, the app refuses to start and says why.
- **`sanitize_filename`** turns `.` and `..` into `_` and `__`. Other names are
  as before.
- **Outbound calls** (webhooks, OAuth2, `Egress`) also refuse `5f00::/16`,
  `2001::/23`, `100::/63` and `192.88.99.0/24`. If you call a server there, list
  it in `RUSTANGO_OUTBOUND_ALLOW`.
- **`escapejs`** also writes `$` and `{` as `\u0024` and `\u007B`. JavaScript
  reads the same text.
- **`change-password`** and `change-operator-password` refuse a new password
  equal to the current one.
- **`prune` and `flush`** refuse a table, app or model name that does not
  exist. Check your scripts.
- **`make:worker`** is refused in a tenancy project; use `run-workers`.
- **`DatabaseSettings::resolved_backend()`** gives `None` for a `backend` or
  `driver` name that no driver has. Before, it gave `postgres`.
- **`CreateView`, `UpdateView`, `DeleteView`** panic at start on `rustango_orgs`
  and `rustango_org_hosts`. Use a ViewSet, the admin or the operator console.
- **`oauth2_router`** over HTTPS names its flow cookie
  `__Host-rustango_oauth_flow`. A sign-in in progress during the upgrade starts
  again. A callback opened twice answers `400`.
- **`order_by` before totals** (`aggregate()`, `annotate`, `values().annotate`)
  now sorts the result. A column that the result does not have is refused with
  `QueryError::OrderNotInResult`; before, the order was dropped. Remove such an
  `order_by`, or group by its column.
- **`AppBuilder` on the prod tier** refuses to serve sign-in pages while the
  account lockout counts in one process only. Call
  `rustango::cache::configure_shared(cache)` with a Redis or database cache first.
- **Tenant webhook:** a slug over 63 characters, or with a hyphen at either end,
  gets a 4xx. Before, it got `202` and the run failed.
- **`ensure-tenant-roles --adopt`** takes about 20 seconds longer per tenant.
- **MCP metadata:** `authorization_servers` holds the issuer, such as
  `https://h/mcp`. A client that opened it as a document must add
  `/.well-known/oauth-authorization-server`.
- **`MediaManager`:** `tag`, `set_tags` and `move_to_collection` return
  `MediaError::NotFound` for a missing or deleted row. They read the row first,
  one more query per call.
- **Command flags:** a value that starts with `--` needs the equals form, such as
  `--password=--x`. A flag given twice is refused. Check your scripts.
- **Exit codes:** a lost database during `prune`, `clear-cache`,
  `createeventstable` or `create-admin` gives 1, not 65.
- **`ensure-tenant-roles`** goes on past a failed tenant and fails at the end.
- **SSO `role_map`:** a list item with a comma or line break, such as
  `["Sales, EU"]`, is refused, and that provider's sign-ins with it. Write
  `["Sales", "EU"]` for two roles.
- **`confirm_password_reset_into`** and `confirm_password_reset_single_use_into`
  return `AuthFlowError::Expired` when no row has the user's id.
- **SSO errors:** a database failure during a sign-in is `config`
  (`unavailable` for members through a central host), not `nouser` or `refused`.
- **`ensure-tenant-roles --rotate-generation`** is refused while
  `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` is set. Finish the secret rotation first.
- **S3 disks:** a disk in the settings with only one of `access_key_id` and
  `secret_access_key` is refused at start. Set both, or neither.
- **`[i18n] locale_paths`:** a language in two folders has the keys of both; a
  key in both takes the later text. Before, the later folder replaced the
  language. Remove texts from the earlier folder that you no longer want.
- **`413` answers** say `request body too large`, not `payload too large`.
- **Extra tenant hosts** answer 503, not 404, while `rustango_org_hosts` cannot
  be read. The registry login needs `SELECT` on it.
- **Hand-built servers and command binaries:** `scoped_pool`, `acquire` and
  `ddl_pool` return `TenancyError::Maintenance` for a tenant whose migrations
  failed. This reads the registry at most once every 5 seconds.
- **MySQL:** a path prefix and the `X-Org` header must have the exact letter case.
- **Jobs:** a job that returns `JobError::Store` because the database was busy or
  away is tried again, up to `MAX_ATTEMPTS`. Its work runs again, so make it safe
  to repeat.
- **Feature flags** are off while the cache cannot be read, also for users with
  their own "on".
- **Flash messages** need a secret that is not empty.
- **`authenticate_user` and `authenticate_operator`** return `Ok(None)` for a
  stored hash that cannot be read, not an error. The error is in the log.
- **Tenant admin forms:** a sign-in or code POST without a valid CSRF token gets
  a redirect back to the form (303), not `403`.
- **Two-factor sign-ins:** nobody is signed out by the upgrade. A person who
  enters a code during it may have to start that sign-in again.
- **`CacheScope::global(..).app()`** refuses `delete_prefix("")`, `"t"` and other
  beginnings of `tenant`. Use the root cache if you mean every tenant.
- **SQLite arithmetic:** a `Decimal` divided by a whole number keeps its fraction
  (7.00 / 2 is 3.5, not 3), and `cast` to a whole number rounds (3.7 is 4, not 3).
  An `update` that uses them saves the new values. Rows saved before stay as they
  are.
- **SQLite `%`** on a `Decimal` or a float is refused with
  `SqlError::OpNotSupportedInDialect`; it gave a wrong rest. `cast` both sides to
  a whole number first.
- **Many-to-many `where_has`, `where_doesnt_have` and counts** leave out targets
  that a soft delete or a global scope hides.
- **Runtime tables:** a drop or rename of a table is refused while a table that a
  newer version of the app wrote names it. Do it from the newer version.
- **Soft-delete column:** `ModelForm`, `ModelFormFor` and the admin's forms never
  set it. An app that restores rows through a form must call `restore`. Naming the
  column in `ModelForm::fields` is a validation error.
- **`ModelFormFor`:** a left-out field with a column default is left to the
  database, not reported as required. `into_update_query` no longer sets the
  primary key.
- **`ListView`:** `?page=99` of a list with 3 pages shows page 3, not an empty page.
- **`Params`** refuses a NUL byte with a 400.
- **Email templates:** a template that exists but fails to render is
  `EmailRenderError::Tera`, never `Missing`.
- **`admin(...)` lists** are checked by the compiler. A name that is no field of
  the model, an unknown widget, or an entry such as `"slug"` where
  `"slug:title"` is meant does not compile. Correct the name, or remove it: it
  had no effect. `list_display` is not checked, as it may name computed fields.
- **`where_raw` with `WhereExpr::ExprCompare`:** `Expr::Column` names a column of
  the queried model. For a column of a table you joined yourself, write
  `aliased("alias", "column")`; the bare name is now `QueryError::UnknownField`.
- **Filters through a relation or on a date part** refuse a value of the wrong
  type with `QueryError::TypeMismatch`: `"author__age"` with a text,
  `"created__year"` with `"2026"`, `"created__date"` with a full time. Give a
  number, or a `NaiveDate`.
- **`purge-tenant` on PostgreSQL** is refused when the tenant's login may not
  read which database it is on. By default every login may. On a locked-down
  server run `GRANT EXECUTE ON FUNCTION pg_control_system() TO <login>` in the
  tenant's database first.
- **`url_template` and the webhook's `UrlPolicy::Template`** need `{slug}`.
  Without it a tenant that uses the template does not open, and the webhook
  answers `403`. Put `{slug}` in the template, or give each tenant its own URL
  with `edit-tenant <slug> --database-url <url>`.
- **The audit log** also has rows from the command line (source `cli`), the
  registry admin (`user:<id>`) and the provisioning webhook (`webhook`). A
  `manage` command fails when it cannot write its row.
- **An empty PostgreSQL range** is an error when read, by `Range<T>`,
  `values_dict()`, raw queries, the admin and the REST API; a list that holds one
  fails too. Leave such rows out with `NOT isempty(column)`, or make the column
  nullable and store `NULL`.
- **Turning on two-factor sign-in** in the operator console or the bare admin
  signs the user out everywhere else.
- **`RUSTANGO_TENANT_MIGRATOR`** that is set but is not `user:password` stops
  every `dbmigrate` command and the boot migration. Correct it or unset it.
- **Data steps (migrations v2)** refuse a text longer than the column's
  `max_length`, also on SQLite. Cut it in the step first.
- **Merges (migrations v2):** two branches that touch the same column through an
  index filter, an included column or a generated column are now a conflict.
  Put one file after the other.
- **Exit codes:** a database that is away during `dbmigrate` gives 1, not 65.
- **`testkit`:** `.json(…)` of the test client panics on a value that does not
  serialize, and `send_following_redirects` on a body over 16 MiB. Before, both
  sent an empty body.
- **Audit log values:** entries written by the admin hold JSON and array fields as
  JSON (`{"a": 1}`), not as text (`"{\"a\": 1}"`), and decimals at their
  scale. Entries logged before stay as they are; a reader of `changes` must take both.
- **`POST /__audit/cleanup`** answers 400 without a valid `days` or `keep`, or
  with an unknown `mode`. Before, it used a default. Check scripts that post it.
- **Admin receivers:** `admin_post_save` and `admin_post_delete` run in a
  background task after the commit. One that panics is logged; it no longer
  turns the answer into a 500.
- **Translations editor and bulk invites** need a user who is a superuser now, not
  one whose session still says so. An admin without a login stays open.
- **Keys `.` and `..`** are refused for new rows in ViewSets, HTML views,
  `ModelForm` and runtime tables. Existing rows still save.
- **Deleting a tenant user in the admin** also deletes its agent keys and passkeys.

## 0.99.4

Nothing to change in your code.

- **MySQL with `binlog_format=STATEMENT`:** creating or editing a tenant now
  fails with error 1665, because it runs at READ COMMITTED. Use `ROW`, the
  default, or `MIXED`.
- **`AFTER` triggers that change the same row:** on PostgreSQL and SQLite a
  ViewSet now answers with the row its `INSERT` or `UPDATE` returned. A change
  such a trigger makes shows on the next read, and is not in the audit entry.
  `BEFORE` triggers and column defaults show as before.
- **Database job queue:** the idle workers of a queue now share one look per
  `poll_interval`. Lower it if you relied on many workers to find due jobs sooner.

## 0.99.3

Nothing to change in your code. There is no migration.

- `{:?}` of a `CompiledStatement` or `BindParams` no longer prints the bound values. Read them with `params()`.
- Templates get `LANG` and `LANG_DIR` when `LocaleMiddleware` runs. A template
  that tests whether `LANG` is defined now finds it. Your own `LANG` still wins.
- `html_tera()` already has `translate`, `translate_plural` and the language
  helpers. Your `i18n::tera_tags::register` still replaces them.
- The admin and the operator console have a new **Docs** link for signed-in
  users. To hide it set `docs_link = false` under `[admin]`.
- `[admin] session_timeout_minutes` is back, and now it works: it signs out a
  user who sends no request for that long. It is off by default. While you roll
  it out, servers of the older version still accept a quiet session.
- New fields: `AdminSettings::docs_link` and `session_timeout_minutes`,
  `RouteConfig::docs_link` and `tenant_idle_timeout`, and
  `TenantSessionPayload::seen`. All three types are `#[non_exhaustive]`:
  nothing to change. Old session cookies keep working.

## 0.99.2

Without tenants and without `rustango-telemetry`, nothing in your code changes. There is no migration of its own.

- **`rustango-telemetry` 0.2 has no wrappers.** Only for apps that use 0.1. Remove `traced_queue`, `traced_cache`, `traced_storage`, `traced_mailer`, `trace_logins()` and the crate's features `jobs`, `cache`, `storage`, `email` and `login`. Handlers take `Extension<Arc<DatabaseJobQueue>>` again. For a cache, disk or mailer you build yourself use `rustango::cache::observed`, `storage::observed` or `email::observed`. The table is in [the telemetry guide](docs/telemetry.md#coming-from-version-01).

  Jobs that wait during the deploy still have the old key `_trace` inside. Most jobs ignore it: nothing to do. A job with `deny_unknown_fields` or `#[serde(flatten)]`, or one that is an enum or a map, does not. For those:

  1. On 0.1, deploy `traced_queue(queue).without_key()` everywhere.
  2. Wait until all older jobs are gone, also delayed and failed ones.
  3. Upgrade. From then on one deploy is enough, forwards and back.

  Two more things change. A job queue that is not rustango's has no spans any more: put `rustango_telemetry::task` around the work in its worker. And cache calls count against `max_queries` together with the queries, 200 for one request: raise it with `Setup::max_queries` if a page now says that spans are missing.

  There is no migration, unless your `rustango_jobs` table is older than 0.60.1 and has no `context` column.

- `migrate-tenant-storage --dry-run` connects to both databases and needs
  `pg_dump` and `psql` on `PATH`, like the real move.
- `repair-tenant --storage-mode` on Postgres refuses a mode that the row's
  `database_url` contradicts.
- `ensure-tenant-roles` and `reseal-tenant-secrets` skip a tenant row they
  cannot read, do the others, and still exit with an error.

## 0.99.1

Nothing in your code changes. Run your migrations as usual: `dbmigrate apply` (engine v1: `migrate`).

- **Are you on engine v2 with tenants, and coming from a version before 0.96?** Skip 0.99.0 and go to 0.99.1: `dbmigrate apply` failed there with a missing column, `login_generation`.
- **Are you on engine v2, with tenants that have their own database login (made with `--server`), and coming from 0.96–0.98?** Skip 0.99.0 too: its first `dbmigrate apply` failed for these tenants with "column made_by_app does not exist". If you already saw that, run it again.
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
- **Clean old audit rows that hold a secret key.** If you audit a table whose foreign key points at a secret, such as a session token, rows written before 0.99.0 still hold that key. Delete them with `manage audit-cleanup`. New rows store `[set]` or `[changed]`.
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
- **`migrate` adds a column to `rustango_tenant_databases`.** `made_by_app` is on for a database an app's setup made, and off for every row you have now: those are the tenants' own databases. Run `migrate` (engine v1: `makemigrations`, then `migrate`) on the registry before you start the new version. It adds one column with a default and changes no row. Without the column, creating or purging a tenant on a saved server fails. From 0.99.1 the app does not start without it, and names the command to run.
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

## Older versions

The notes for 0.80.0 and older are in [history/UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/history/UPGRADING.md).
