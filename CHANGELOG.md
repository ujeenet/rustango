# Changelog

All notable changes to rustango. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project loosely follows [SemVer](https://semver.org/) — with the caveat that nothing pre-1.0 has a stability guarantee.

## [Unreleased]

### Changed

- `make:viewset` lists the model's fields instead of only `id`, leaves out secrets and names them, and mounts the new ViewSet: in `src/main.rs`, or in `src/urls.rs` on a tenancy project. It is still read-only until you add a guard, but anyone can read a mounted one, so check its `fields`.
- The `make:*` generators declare the new module in `src/lib.rs`. Before, they printed the line to add.
- Admin: a string field with a `max_length` up to 255 is a one-line input; the limit was 80. For a bigger box, set `formfield_overrides = "field:textarea"`.
- Admin: lists show a date and time as `2026-01-31 14:05:09 UTC`, not as `2026-01-31T14:05:09.123456Z`.
- The warnings about login limits and other stores that count in one process are logged at `debug` when `RUSTANGO_ENV` is `dev` or `test`. With it unset they stay warnings.
- A new start page for a new project, and for `Cli::with_welcome()`: your first model as code, wired to its table, admin page and API, and the next commands to run. `server::welcome::Welcome` renders it, so `src/views.rs` holds one line. Outside the `dev` and `test` tiers it says only that the app is running.
- `cargo rustango new`: `.env.example` sets `RUSTANGO_ENV=dev`, the printed steps no longer begin with a `dbmigrate make` that has nothing to do, and the README of a SQLite project starts with the way that needs no Docker. On a server set `RUSTANGO_ENV=prod`, as before.

## [0.99.1] — 2026-12-25

### Fixed

- Upgrading a tenancy project on migrations engine v2 from a version before 0.96 failed: `dbmigrate apply` and the migration at start read the tenants before they added the new column `login_generation`.
- An app started on a registry that is not migrated yet stops with "the registry database is older than this app: run `migrate`" (the new `TenancyError::RegistryBehind`). Before, it stopped or failed later with a database error about a missing column.
- An old tenant row can say `postgres` on a SQLite or MySQL registry, and 0.99 refuses such a tenant. Migrating the tenants now corrects the row when the tenant's database URL is of the registry's kind. `repair-tenant` does so too; before, it refused.
- Upgrading from 0.96–0.98 to 0.99.0 on migrations engine v2, with tenants that have a database login of their own: the first `dbmigrate apply`, or the migration at start, failed for each of them with "column made_by_app does not exist" and worked only the second time. It works the first time now.
- `showmigrations`, `check` and `forget-pending` work on a registry that is not migrated yet.
- Tenant jobs: a tenant whose database answers late no longer waits behind tenants whose database never answers. Its first job could wait a minute when many tenants were on a server that hangs. Now the two kinds wait in lines of their own, first come, first served.
- SQLite: a job claim no longer fails when `migrate` adds columns to the job table under running workers. The connection was lost, and the job waited until its lock ran out.
- MariaDB with `innodb_snapshot_isolation` on: the error 1020, "Record has changed since last read", counts as a lost conflict. `atomic_retry` runs the block again, an API answers 503 with `Retry-After`, and `atomic` knows that the server undid the whole block. Before, the error was a 500, and later statements of the block ran without a transaction.
- A write whose audit row meets a deadlock, a lock timeout or a lost connection answers 503 and can be tried again, as when the write itself meets one. Before, it was a 500.
- ViewSet: a create on a model with an object-permission hook or a queryset scope answers 503 when the database is away or the write lost a conflict, and 409 for a duplicate the database finds at commit. Before, both could be a 500.
- A tenant setup hook that gives up on `create_database`, by a timeout or a `try_join!`, no longer leaves the database behind. The run waits for it and its rollback drops it. Before, a retry for the same tenant was refused until someone dropped it by hand.
- `MediaManager::purge_orphans` keeps the row of an unconfirmed upload for 1 h 15 min, as `purge_pending` does. Before, a short age could remove the row while its upload URL still worked, and a file sent later was never cleaned up.
- PostgreSQL: `migrate-tenant-storage --to schema` refuses a tenant whose database has tables in a schema besides `public`, and names it. Before, only `public` moved, the command reported success, and it told you to drop the old database with the rest still in it.
- `testkit`: a test on MySQL or MariaDB that ends right after a failed write no longer hangs when its scratch database is dropped. The drop now ends the connections still open on it, as it does on PostgreSQL.

## [0.99.0] — 2026-12-24

### Breaking changes

- MySQL and MariaDB: `funcs::length` counts characters (`CHAR_LENGTH`), as on PostgreSQL and SQLite. Before, it counted bytes. See UPGRADING.md.
- `trunc_year`, `trunc_month`, `trunc_day` and `trunc_date` are replaced by `bucket(x, DateKind::Month)`, which gives a date on every database. Before, PostgreSQL gave a timestamp and the others text. See UPGRADING.md.
- `AggregateExpr` has one form for a total, `Agg { func, arg, distinct }`, and `CountAll`. `AggregateExpr::Sum("col")` and the others are functions that build it. `AggregateQuery::group_by_exprs` holds `GroupExpr`. See UPGRADING.md.
- SQLite: `avg` of a `Decimal` reads as `SqlValue::F64`, as on the other databases.
- A database queue that fails to store a job returns `JobError::Store`, not `JobError::Queue`, from `enqueue` and `dispatch`. So does a `cancel` whose database fails. `Queue` now only means a job the queue refused, such as one without a handler. Before this, a schedule whose job insert failed once, for example on a lock timeout, was recorded as "Task missing" and lost that run. Now the clock rolls back and tries again. See UPGRADING.md.
- A ViewSet with a cursor on a `requires_perm` column, or a `many(writable)` over a link table with a soft delete or global scopes, does not mount. The cursor token carried the hidden value, or the pages failed; a hidden link row blocked a new link. See UPGRADING.md.
- Runtime models moved to the new crate `rustango-dynmodels`. `rustango::dynmodel` and the feature `dyn_models` are gone, also from `batteries`. The log target is now `rustango_dynmodels`, and `DynModel::pk` returns an `Option`. See UPGRADING.md.
- Login, CSRF and single sign-on cookies are `Secure` unless `RUSTANGO_ENV` is `dev` or `test`, also in an app that does not use `manage`. Before, only the prod tier had them, so an unset variable sent plain cookies. `[security] secure_cookies` and `set_secure_cookies` still win, also when the admin was built before the settings were read. The log says how to work over plain HTTP. See UPGRADING.md.
- A ViewSet throttle counts per signed-in user inside their tenant, else per IP. Without the `tenancy` feature only a `SessionLayer` login (feature `sessions`) counts as a user. `ThrottleKey::Ip` keeps the old count per IP. See UPGRADING.md.
- `KeyBy::User` and `KeyBy::UserRoute` count a `SessionLayer` login as one user too. Before, such a request counted by IP.
- `ThrottleRule` is `#[non_exhaustive]`: build it with `ThrottleRule::new(max, window_secs)`.
- `atomic`, `atomic_with` and `atomic_retry` end with the app's own error, any `E: From<ExecError>`. A call that names no error (`Ok(())` inside, `.await?` outside) needs `Ok::<_, ExecError>(())`. See UPGRADING.md.
- A negative `limit` or `offset` fails with the new `QueryError::NegativeSlice` when the query is built, on every database. SQLite read a negative limit as "no limit" and returned every row; the others failed at run time.
- A complete set of separate database variables (`DB_HOST`, `DB_USER`, `DB_NAME`) now wins over `DATABASE_URL`. Before, `DATABASE_URL` won. An incomplete set beside a URL is ignored, also one that lacks the password or the TLS option the URL has. A `DATABASE_URL` from the shell wins over `DB_*` from `.env`. One warning names the address in use, without the password. This also decides where migrations run: see UPGRADING.md.
- `DbDriver::default_port` returns an `Option`: the new `DbDriver::Sqlite` has no port.
- The hash of a data step has a new form that no longer depends on the Rust compiler, comments, spaces, line breaks or trailing commas. Braces that a formatter adds or removes still count, and so does a comma after a closure's last parameter. `apply` accepts the old hashes and replaces them. See UPGRADING.md.
- Wrong arguments to a `manage` command always exit with 65. Tenant commands, `run-server`, `run-workers` and commands built with `ArgSpec` used to exit with 1. The error is the new `TenancyError::Usage` or `MigrateError::Usage`. See UPGRADING.md.
- Commands that take no arguments, such as `status`, `about` and `createeventstable`, refuse one. Before, they ignored it and ran.
- `RunKind::ALL` is `[RunKind; 7]`: it gains `RunKind::Setup`, the run of **Rerun setup**. See UPGRADING.md.
- `DatabaseNameTemplate::parse` returns `TemplateError`, and a name-only create that finds no slug, no database name or no server returns `TenancyError::Naming(NamingError)`, not `Validation(String)`. `provision::default_server` returns `DefaultServer`. See UPGRADING.md.

### Changed

- The admin's form says "Your changes were not saved." above its errors.
- API errors say what happened: a missing row is a 404, a duplicate a 409, and a lost conflict or an outage a 503 with `Retry-After`, in handlers, ViewSets, media and tenant lookups. A timeout has the code `gateway_timeout`. See the table in UPGRADING.md.
- The text of a 5xx `ApiError` goes to the log and never to the client, also on a router without an error format.
- A page load in a browser that ends in a 4xx or 5xx gets an HTML error page by default, in `server::Builder`, `AppBuilder` and `Cli`. API clients, `fetch`, htmx, `HEAD` and an app's own HTML errors do not change. `[errors] enabled = false` or `.error_pages(None)` turns it off. See UPGRADING.md.
- The generated HTML views, the admin, the operator console, the `*_or_401` and `*_or_403` gates, the IP filter and maintenance mode answer a refused page load with an error page, not with JSON. The status stays, and API clients still get JSON. A page for a logged error shows its id (`error_id` in your own templates).
- The built-in error page costs a request that succeeds no allocation, and it no longer looks up the signed-in user. With your own `errors/*.html` a page load still copies the cookies.
- New projects use `DB_DRIVER`, `DB_HOST`, `DB_USER`, `DB_PASSWORD` and `DB_NAME`, not `DATABASE_URL`, and no longer list `dotenvy`.
- `about` prints the line `database:` instead of `DATABASE_URL:`, and the messages about a missing or local database name both styles.
- ViewSet throttles count in the app's shared cache when there is one, so all servers share one limit. Without a shared cache each process counts alone, as before, and boot says so. This needs no new feature; Redis needs `cache-redis`. A database cache needs its own pool when `atomic_requests` is on.
- A ViewSet throttle has one budget per mount, by the full path. Two copies of `/posts` nested under `/a` and `/b` no longer share a limit.
- The server warns at start when the settings turn `Secure` cookies off and `RUSTANGO_ENV` is not set.
- An app without `manage` that runs single sign-on on the central host may use plain cookies on the `test` tier too, not only on `dev`.
- A purge no longer waits without end for another session's lock. After about 15 seconds it fails with the new `TenancyError::InUse`, on PostgreSQL, MySQL and MariaDB; nothing is dropped then, and running it again finishes the job.
- A purge deletes the tenant's media files only after its database or schema is dropped. It writes the list of files down first, so a purge that died in between still finds them when you run it again. Files of a database the tenant no longer has are never deleted, because another tenant may use them. A disk that fails five times in a row is not asked again; what is left is reported.
- A purge that stops after something is gone fails with the new `TenancyError::PurgeStopped`, which names what is gone and holds the report. PostgreSQL drops a tenant's schema and its sibling schemas together or not at all; MySQL drops the tenant's own database before the siblings.
- `decommission` records a purge as a run, as the command and the console do.
- A purge goes on when the client goes away: a closed tab or a request timeout no longer stops it halfway, in the registry admin and in the console. A purge that panics closes its run, so you can run it again at once.
- The registry admin's **Purge** deletes the tenant's logo and favicon files, as the console and the command do. An app that builds its own `Provisioner` names their storage with the new `Provisioner::with_brand_storage`.
- A login a purge or a storage move cannot drop is turned off, so its old password no longer works. One that owns a database or data stays on, because another app may use it. `LoginError::Kept` says which.
- A purge or password change refused because another one runs says when that one was last seen and when to try again.
- Two purges or password changes of one tenant opened at the same moment no longer both start: the second waits for the first and is refused. Before, a double-clicked purge on PostgreSQL or MySQL could run twice.
- A purge waits for other servers to see the tenant switched off (10 seconds by default, `RUSTANGO_HOST_GEN_CHECK_SECS` times two) before it lists the media files. Before, a file saved on another server in that time stayed in storage. Keys of uploads still pending are in the new `Report::media_pending`: their file may still arrive.
- The job queue builds its tables and statements with the ORM. Tables, columns, indexes, locks and round trips stay as they were, so there is nothing to migrate, and workers of 0.98.0 and 0.99.0 can share a database.
- A database name on a saved server may hold `_`, for names such as `app_0a1b2c3d4e5f_web`. MySQL grants escape it.
- `create-tenant <slug>` on MySQL or SQLite with no `--database-url` or `--server` uses the default saved server instead of refusing.
- The console's New tenant form asks for the name first; the slug is optional, under **Advanced**.
- With two or more saved servers and no `default_server`, a name-only create is refused (`NamingError::NoDefaultServer`) instead of falling back to a schema.
- `migrate-tenant-storage` refuses a tenant that has databases its app made.

### Security

- The sign-in hand-off value is now hidden in logs.
- Deleting a user in an admin inline row deletes that user's SSO links, as the delete page does. Before, the links stayed, and a later user given the same id could be signed in through them. An inline row can no longer delete or deactivate the last active operator.
- A user edited or added in an admin inline row gets a hashed password that passed the password policy, and unticking `active` there ends their sessions. Before, the typed password was stored as it was. Inline rows now run every `AdminDerivedField` hook, as the row's own page does. See UPGRADING.md.
- The audit log stores `[set]` or `[changed]` for a foreign key whose target key is a secret, such as a session's token. Before, it stored the key itself. Rows written before keep it: remove them with `audit-cleanup` if you audit such a table.
- The audit log masks a secret column that only a custom user model has, or any other model sharing a table. Before, it checked just the first model on the table, often the built-in `User`, and stored the value.
- The `<name>_exists_expr` and `<name>_not_exists_expr` helpers of `reverse_has(...)`, and the `through(...)` accessors, skip soft-deleted rows and apply global scopes, as `where_has` does. Before, a post whose only comments were trashed still counted as having comments.
- An error about an unknown database driver no longer shows a URL that was put there by mistake, and one about an unreadable password file no longer shows the path.
- The session limit of an SSO provider (`session_ttl_secs`, `superuser_session_ttl_secs`) also counts for the tokens of `POST <prefix>/sso/redeem` and all their refreshes. See UPGRADING.md.
- `POST <prefix>/logout` ends the session also when the request has a JSON content type and no body, or a body it cannot read. A body it cannot read still gets a 4xx answer, after the logout.
- The media router's permission check reads `POST /uploads/begin`, `POST /collections` and `POST /media/{id}/move` bodies the same way the handler does. Before, a body with a repeated key showed the check no `uploaded_by_id`, `collection_id` or `parent_id`, so a non-superuser could file an upload as another user, or into a collection they may not view.
- Jobs: a sealed job's error is withheld in `last_error` and the dead row, as in the history, unless the job sets `HISTORY_ERRORS`. Before, the Jobs page showed the full text, which can quote the payload, to staff who may not see the payload. See UPGRADING.md.
- Jobs: with no dead-letter callback, the worker logs a dead sealed job's error as the dead row keeps it, its length and hash unless the job sets `HISTORY_ERRORS`. Before, the log had the full text.
- A user linked to a shared "SSO only" provider can no longer sign in with a password in a build with `tenancy` and `sso` but without `admin-sso`. The rule was missing there.
- The `next` address of a member sign-in on a path-prefix tenant must stay under that prefix, also after `..` is worked out, as in the tenant admin.
- The tenant admin stores an upgraded password hash only after the second-factor code. Before, the password alone wrote it, which ended the user's other sessions.
- Runtime models: deleting a row in the admin or over REST needs the rights on the rows of other tables that go along or lose their link, as for compiled models. Before, a `CASCADE` or `SET NULL` link changed them without asking.
- `user_login_failed` is sent for each refused sign-in: with the reason `Locked` when a rate limit or the account lock refuses it, for a wrong authenticator code or a bad one-time code of an app sign-in, and for a sign-in that fails at the provider. A server that is busy or a database outage still sends nothing. If you count these signals, expect more of them.

### Added

- A runtime table's form and REST API tell which rule a row breaks, by the rule's name and formula. Other tables get the general answer, as before.
- The admin shows the rows of tables made at run time, in its normal pages: list, form, delete, bulk delete and audit log. It needs the add-on crate `rustango-dynmodels` with its feature `console`; without it nothing changes. A view or a summary table is a list to read there, with sort, filters and export. Guide: [runtime models](docs/runtime-models.md#pages-in-the-admin).
- Totals over a formula: `sum(Sale::price.f() * Sale::qty)`, also with a joined column. Whole numbers are 64 bits wide on every database, and past that an error; a `Decimal` stays exact. Mixing a `Decimal` with a float is refused.
- `bucket(x, DateKind::Month)`: date buckets for day, week, month, quarter and year, in UTC or a fixed offset, with the first day of the week you name. `.dates()` takes weeks and quarters too.
- `.group_by_expr("month", expr)` groups by an expression and returns its value.
- `decimal_div(a, b)`: a decimal division with 10 places, the same on every database, and `NULL` for a zero divisor.
- `rustango-dynmodels` has the feature `tables`: `TableEditor` makes and changes tables while the app runs, with relations, indexes, checks, calculated columns and a history. Queries follow relations, and many rows are written in one call. CSV files are imported and exported. Saved questions are views, and summary tables keep an answer that a job refreshes. A formula can have a name, and the database can keep old versions of a row. People do all of it on the admin page "Warehouse", also the questions, in one form. New guide: `docs/data-warehouse.md`.
- Runtime tables: a new definition of a named formula is checked against rows, limits and views before anything changes, old rows have the time of the write and never mix two columns or two tables.
- Runtime tables: `get_or_create`, `update_or_create`, `insert_missing`, `update_many` and `defer`, the many-row calls in your own transaction (`_on`), and the named validators of a model (`email`, `url`, ...) on a runtime column.
- `[audit] redact_paths = ["/t/{token}"]` and `AccessLogLayer::redact_path` hide secrets in the path: the access log, the request span and the error line of a panic write `/t/[redacted]`. `{*rest}` hides the rest of the path.
- `ArgError::new`, so a command of your own can refuse a bad value with the same exit code as the built-in ones.
- `Cli::error_pages` and `ErrorPagesLayer::navigation_only`.
- `ErrorCode`: the list of all error codes, with `ApiError::from_code` and `ApiError::with_retry_after`. `ApiError::unavailable` sends a 503 with your own text. The docs have the table.
- `[database]` takes the address in parts: `driver`, `host`, `port`, `user`, `password`, `password_file`, `name` and `params`, also as `RUSTANGO__DATABASE__*`.
- A tenant's `database_url` can be `env://ACME_DB_*`: the address is built from `ACME_DB_HOST`, `ACME_DB_USER` and so on.
- `DB_HOST` can be a socket path or an IPv6 address.
- `rustango::env::load_dotenv()` reads the `.env` file and remembers which variables came from it. Use it in place of `dotenvy::dotenv()`: see UPGRADING.md.
- `[tenancy]` settings `max_cached_database_pools`, `database_pool_max_connections`, `max_cached_scoped_pools` and `scoped_pool_max_connections` size the tenant pools without a new build. Unset keeps the defaults, `0` stops the start, and a number set in code wins. New projects have them in `config/default.toml`, commented out.
- `Cache::incr_within(key, by, max, ttl)` adds to a counter only when the result is at most `max`. A cache of your own needs no change, but a wrapper around another cache should forward it.
- `check --deploy` warns when a tenant pool cap is smaller than the number of active tenants.
- New workspace crate `rustango-telemetry` 0.1.0: sends one span for each request, your own spans, request metrics and, when asked, the logs to an OpenTelemetry collector. A span never holds the real path or the query, and error texts only when asked, and an outside caller's trace is linked, not joined. Each process has its own instance id, so many pods can share one service name, and SQL text is never sent. The admin and the operator console are traced as `GET /admin` and so on, without table names or keys. Each database query has a span inside its request, named after its words and tables. Log lines name their `trace_id` and `span_id`. Guide: `docs/telemetry.md`.
- `rustango-telemetry` also has spans for background jobs, with a link to the request (`traced_queue`), calls to other services (`send`), work outside a request (`task`), and the cache, files, mail and sign-ins. Each is one line in your app. No key, file name, mail address or error text is sent.
- Admin lists sort by a click on a column header, or with `?sort=title` and `?sort=-title` in the address. It works with search, filters and pages. Only listed columns sort, never a secret one.
- Admin forms show a foreign key as a `<select>` of the target's rows, in inline rows too. Only rows the user may see are listed, and more than 100 rows give the search input of `autocomplete_fields`. `autocomplete_fields` of an inline's child model works too.
- `RetryError`: shows `atomic_retry` the database error inside an app error. Only a conflict there runs the block again; an error of your own never does. `TenancyError`, `MigrateError` and the other framework errors that hold an `ExecError` have it.
- Aggregates take the field name too: `sum("author")` for a field stored in `author_id`.
- Tenants from a name only: `ProvisionRequest::named("Acme Corp")`, `create-tenant "Acme Corp"`, a webhook payload with `display_name` and no `slug`, and the console and admin forms all make the slug from the name (lowercase ASCII, accents dropped, `-2`, `-3` … when taken) and use the default saved server. `tenancy::slug_from_name` makes the same slug. A slug you give still wins. `create-tenant` gains `--slug`; a name without a storage flag goes to the default saved server on PostgreSQL too.
- `[tenancy.provision]`: `database_name` names a new tenant database on a saved server from a template (`{slug}`, `{slug_underscored}`, `{random:N}`), such as `app_{random:12}_web`; `default_server` picks the server a request without one uses. In code: `tenant_database_name` on `Cli`, `Builder` and `TenantPools`, and `TenantPools::tenant_database_name_template`. A taken random name is drawn again; with `[tenancy.schema_aliases]` the name must match its pattern, checked before anything is made.
- App setup hooks: `on_tenant_provisioned(|ctx: ProvisionContext| …)` runs after the migrations and the first admin, before the tenant goes live. `ProvisionContext::step` logs a step in the run, `create_database` makes another database on the tenant's server (recorded, dropped on rollback and purge), `on_rollback` registers an undo. `on_tenant_purged` runs in a purge, `tenant_status` fills a status panel, and `on_first_admin` lets the app create the first admin and give its own set-password link (`AppAdmin`, `Handover::ByApp`).
- **Rerun setup**: a button on the tenant's console page and its admin page, `rerun_setup` and `TenantProvisioner::setup_in_run` run the setup hooks again on a live tenant, in a run of kind `setup`.
- Registry admin: **New tenant** on the Organizations list and **Tenant actions** (status, the app's databases, Rerun setup, Purge) on a tenant's page, through the same provisioner as the console. `provision::set_admin_provisioner` installs it for an app that mounts its own registry admin; the server does it when provisioning is on.
- Admin: a labelled GET custom view gets a button in the top bar of its table's list page, or of a row's page for a `{param}/path` suffix.
- `TenantProvisioner::complete`, `dry_run` (returns `DryRun`: slug, server, database name, host), `has_setup`, `tenant_status`, `database_name_rule`. The console's **Test connection** shows the names a create would use.
- `ProvisionEvent::App` and `ProvisionEvent::DatabaseNamed`; `ProvisionStep::AppSetup`, `AppDatabase`, `AppRollback`; `OperationStep::AppCleanup`, `DropAppDatabases`; `TenancyError::ProvisionHook`; `decommission::Report::app_databases_dropped`; `TenantDatabase::made_by_app`.
- `AdminAppHeading`: your own words over an app in the admin's side menu and home page. The schedules are under "Schedules", no longer "sched".
- `create-admin-role --perm` takes the permissions of tables made at run time.

### Fixed

- SQLite: a read of a runtime table right after another connection changed a column's type sees the new type. Before, a connection could still report the old one, so a changed table looked like a bad value.
- SQLite: a delete in several statements on a connection you took yourself waits for another writer. Before, it could fail at once with "database is locked".
- **Two tenants created with the same name at the same moment both succeed.** The second gets the next slug, with its own host, schema or database and login. When you chose the slug, schema or database name yourself, the second create is refused with the new `TenancyError::Taken`. It no longer suggests dropping what may belong to another create, and it never cleans up the other one's things.
- **A second-factor code is no longer counted as wrong when the database fails.** The sign-in and account pages, the JWT login and SSO answer 503 with `Retry-After`. The try does not count against the lockout and the code stays good. The same goes for a password whose SSO rules cannot be read, also over HTTP Basic.
- A password reset answers 503 with `Retry-After`, not 500, while the database is away or busy, and the set-password page does too. The link stays good. `AuthFlowError::Database` holds a `DatabaseFault` that tells the two apart.
- An operator who is impersonating a tenant gets a 503, not the login page, when the store of ended sessions cannot be read. The session goes on afterwards.
- A process that ends because `RUSTANGO_TENANT_ROLE_SECRET` is missing says so and how to make one. Before, a `main` that returns the error printed only `Login(Secret(Missing))`.
- Requests no longer use up the tenant pool builds of the job workers. With the default `max_pool_builds_per_minute`, workers and sweeps have 600 a minute of their own. A limit you set stays one total for both.
- The admin's detail page keeps the line breaks of a long text.
- A run that a stop cuts off is recorded as `lost` also when the database needs up to a second for the row. Before, the row was missing after 0.2 seconds. On MySQL and MariaDB a locked history table no longer keeps such a job of a tenant waiting for the next reclaim. A shutdown takes at most two seconds more than `shutdown_grace`, before half a second.
- The error for a login name that is taken says that a tenant database dropped by hand leaves its login behind, and when that login may be dropped.
- **MariaDB keeps dates before 1970 and after January 2038.** A `DateTime<Utc>` outside that range was saved as NULL without an error, and a filter with one found nothing. MySQL, PostgreSQL and SQLite were not affected. Rows saved before this release stay NULL: check nullable date-time columns that can hold such dates.
- The admin's bulk menu lists only the actions this user may run, by the rule that runs them. "Delete selected" was offered without the right to delete, and hidden from users who may delete but not change.
- `flush`, `dumpdata` and `loaddata` leave the tables of `rustango-dynmodels` alone, because their rows describe tables that exist.
- Totals and group keys: `floor`, `ceil` and the bit operators give one type on every database (a negative result of a bit operator was a huge number on MySQL), `%` on a `Decimal` or a float is refused with what to write instead (SQLite gave a wrong number), and a `Decimal` constant goes into a formula: `price * dec!(1.2)`.
- `funcs::ceil` and `funcs::floor` work on SQLite. The bundled SQLite has no such functions, so a query with one failed.
- On MariaDB a nullable column without a default is read as having none. It was read as the text `NULL` where runtime models compare a table with its spec.
- **Tenant job workers start every job they find.** One look at a tenant started only one job, so a short job waited for a long one to end when another process had sent both, also in another queue or with a free place (`per_tenant`).
- A fleet migration that ends at once leaves no heartbeat write behind. It could land later and make the record of a killed run look alive, so the next run refused to take it over.
- A request during a database restart or outage gets a 503 with `Retry-After`, not a 500, also when a job cannot be stored or a login cannot read its user.
- The generated API, HTML views, admin and operator console answer 503 with `Retry-After` while their database is down. Lists and other reads answered 500 before.
- A valid access, refresh or MCP token gets a 503 with `Retry-After` while the revocation store cannot be read. Before, it got a 401, so clients signed their users out. The request is still refused.
- A request no longer hangs when the registry database goes silent during the tenant lookup. The lookup now has a time limit and answers 503.
- A `DatabaseJobQueue` frees the limit seat a dead worker left in a queue that no process runs any more, for example after a rename, once its lock is over 5 minutes old. Before, that key had one seat less for good, so its jobs could wait for ever. `TenantJobs` already did this.
- Job workers no longer hang for ever when the database host goes silent and the connections stay open. A claim, a heartbeat and a sweep now have a time limit, and a write of how a job ended gives its worker back after 30 minutes. A job that an unanswered claim had taken goes back with its attempt. Before, the workers took no new jobs until a restart, most of all on MySQL.
- Tenant workers start a job for a free queue within 250 ms when another queue of the tenant, or a limit key, is full. Before, a job dispatched in that state waited up to 5 s.
- A registry database that does not answer no longer slows tenant jobs down. The workers read the org list beside the jobs. Before, every tenant's jobs waited up to 10 s each while the registry hung.
- Many tenants on one database server that hangs no longer hold up the jobs of tenants on other servers. Slow and failing tenants are checked on slots of their own. Before, a healthy tenant's job could wait half a minute or more.
- Rows an MCP tool changes are in the audit log under the agent (`mcp:agent:<id>`). Before, they were logged as `system`.
- An empty nullable field with the `color` or `range` widget stays empty when the admin form is saved. Browsers send black or the middle value for it, and the admin stored that. The input now has a "No value" box, on the form and in inline rows, which also clears a value.
- A refused admin form says what is wrong in plain words, such as "Rating must be a whole number.", and marks that input, in inline rows too. Before, it showed the Rust type and the parser's error. The save bar now sits flush at the end of the page.
- Saving a parent in the admin no longer undoes another user's edit of an inline row. Only the fields you changed in a row are written; a row you did not touch gets no update, audit entry, signal or hook call. If both of you changed the same field, the last save wins. Before, every inline row was written back as the page had shown it.
- The admin no longer changes line breaks in text nobody edited. Browsers send CRLF, so saving a form rewrote text stored with LF, logged it as a change, and an inline row the user may not change refused the whole save. Text that is edited is now saved with LF line breaks.
- An admin inline edit moves the child's `auto_now` columns, as an edit on its own page does. Before, `updated_at` kept its old value.
- The role and grant functions refuse a name longer than its column with the new `GrantRefusal::TooLong`, before they open a transaction. Before, a grant failed with a general query error, a revoke did nothing and returned `Ok`, and `seed_reserved_codename` left it to the database, where MySQL without strict mode cuts the name. `max_codename_len()` and `max_role_name_len()` give the limits.
- ViewSet `upsert_on_put()`: a body that leaves the key out keeps the digits of its decimals. Before, `12345678901234567.89` sent as a number was rounded. With `strict_bodies(true)` a `PUT` can replace a row whose key is the primary key; before, it answered `400` for a key the client did not send. A key the serializer renames is filled in under its new name.
- OpenAPI: the request bodies leave out a field the server always sets: the parent's key of a nested ViewSet, and the owner column of `OwnedBy`. Before, the document required it, and with `strict_bodies(true)` the server then refused every such body. A filter backend of your own names its fields in the new `ViewSetFilter::pinned_fields`. See UPGRADING.md.
- `ModelForm::for_update(..).save(..)` and `PreparedSave::commit` fail when the row to edit is gone. Before, they returned the key as if the edit was saved. See UPGRADING.md.
- A text array in a JSON body takes only strings. Before, `["a", null]` stored the text `null`, and a number or `true` was stored as text. An array column never takes a `null` item, also from a form.
- MySQL and MariaDB: job queues whose names differ only in case or accents, such as "Reports" and "reports", no longer take each other's jobs. Names match exactly, as on PostgreSQL and SQLite. See UPGRADING.md.
- A job that is dead-lettered because its earlier runs crashed records how often it ran. Before, `attempts` in `rustango_jobs_failed` and in `on_dead_letter` was one too high, or more when a worker stopped just as it picked the job up. A job that failed fatally while `rustango_jobs_failed` could not be written shows its real count too, not `max_attempts`.
- The auth gates (`login_required`, `user_passes_test`, `permission_required` and their `_or_401` / `_or_403` forms) answer a failed tenant, session or user read with `503` and `Retry-After`. Before, a signed-in user got `401` or was sent to the login page during an outage or a pool timeout.
- Route layers are built once on every serve path, also behind the engine v2 boot gate and on each host branch of a tenancy server. Before, there they were built again per request, so a layer's own state, such as a `ConcurrencyLimitLayer`'s limit, was not shared.
- With a custom user model on `rustango_users`, FK write checks, `where_has` scopes, template views, fixtures and content types use it, not the framework `User`. The admin and the migrations now pick a table's model by the same rule.
- ViewSet: without `ordering_fields`, `?ordering=` no longer sorts on a `requires_perm` field the caller lacks the codename for. Before, the hidden column's order showed through the rows.
- SQLite: a batched migration step whose batch key is a uuid runs. Before, it failed with a decoding error, as SQLite stores a uuid as a blob.
- MySQL and MariaDB: an `update` that sets a column and also reads it through a JSON path, a subquery or the table's own name reads the old value, as on PostgreSQL and SQLite. Before, it stored the new one. Two such values that need each other's column are refused, as a plain swap is.
- After `union`, `union_all`, `intersection` or `difference`, a filter, a join, `distinct`, `select_related` or a scope change fails with the new `QueryError::AfterSetOperation`. Before, it reached only the first queryset, so `find` and `contains_pk` could answer for the wrong row. `earliest` and `latest` read the merged rows; on a nullable column they fail too. `none()` before a set operation empties only that queryset.
- `delete` and `update` on a `distinct_on` queryset fail with the new `QueryError::DistinctOnDml`, also with a limit, and so do `prune` and `prune --pretend`. Before, the `distinct_on` was dropped and every matching row was written.
- `atomic_requests` reads a write's body, up to 2 MiB, before its block begins. Before, a client that sent its body slowly held a pool connection in an open transaction, so a few such clients could leave no connection for anyone else.
- The two-factor pages of a tenant user work in an app with its own routes, as every new project has: `/account/totp`, `/account/totp/disable` and the code step `/login/totp` answered 404. See UPGRADING.md if your app has a page of its own there.
- A `sum` over a decimal or float column of a joined model keeps its fraction. Before, the total was rounded to a whole number on every database: `13.15` came back as `13`. Relation totals (`annotate_sum` and the like) over a `Decimal` read back as `Decimal` on SQLite too. See UPGRADING.md.
- `dbmigrate down` after a run that stopped part way undoes every operation that ran. On PostgreSQL and SQLite it could undo only the first of several schema changes made in one step.
- `dbmigrate apply --resume-forward` brings back every operation the rollback undid. It could mark a migration as applied while its columns were missing.
- A tenant purged and created again under its slug by another process, such as `manage purge-tenant` and `create-tenant` beside a running server, gets a new pool there. Before, the server kept the old tenant's pool: on SQLite it read the deleted file, so the new tenant saw the old tenant's data and its writes were lost.
- `migrate-tenant-storage` refuses a tenant that has sibling schemas from `[tenancy.schema_aliases]`. It moved only the tenant's own schema or database and left the siblings and their data behind.
- Rolling back a drop with `"restore": "archive"` is fast on a big table: `dbmigrate down` adds an index to the archive before it copies the values back. Before, each row read the whole archive.
- MySQL and MariaDB: `x IN (...) AND y >= ...` uses an index on `(x, y)` for the range again. A list of up to 128 values goes as plain values, padded to 1, 4, 16, 64 or 128 so few statement texts exist; a longer one is still one JSON value. With 300,000 rows and four values the read took 13 ms in place of 36, and MariaDB no longer scans the table.
- MySQL and MariaDB: a `sum` over an integer column that is too big for an `i64` is an error, as on PostgreSQL and SQLite. Before, it returned the largest `i64`. See UPGRADING.md.
- `==` on two `SelectQuery` values compares `distinct` too.
- `--help` exits with 0 on every `manage` command. Some ended with an error, `createeventstable --help` made the table, and `db:dump` and `db:restore` did not know it.
- `cargo rustango new` exits with 2 for a wrong argument, as for an unknown command.
- A worker keeps its hold on a job while it writes how the job ended. Before, a write that waited longer than `reclaim_stuck_after` for a locked table let a second worker run the job again. It does so for 30 minutes at most: a write that hangs longer gives the job up to the next reclaim.
- The admin never names a row by a secret `display` field in lists, facets and suggestions: it shows the primary key. `with_fk_display(true)` on template views does the same in `<column>_display`. If the key is a secret too, both show `set`.
- The docs no longer say that an OpenTelemetry layer joins an incoming trace from the request span's fields. It does not; `rustango-telemetry` reads the header itself.
- A misspelled column in any aggregate (`sum`, `avg`, `count`, `min`, `max` and the rest) fails with `QueryError::UnknownField` when the query is built, grouped or not, and so does a plain or joined column in `having`. `annotate_sum` and its siblings check a many-to-many target too.
- `union`, `union_all`, `intersection` and `difference` no longer panic on a branch that does not compile: the combined query returns the branch's error.
- Switching a tenant to a derived login reports an aborted transaction as itself, not as "changed meanwhile".
- A comment, a line break, a trailing comma or a new compiler no longer makes an applied data step look changed.
- A purge that stopped after it dropped the database can be run again on MySQL and MariaDB, and for a tenant on its own login.
- After a tenant moved out of its schema, the old login role is dropped also when it holds rights on types. When another login gave it rights the registry's login may not take back, the new `LoginError::GrantedByOthers` lists each right with its database, who gave it, and SQL ready to paste.
- Moving a tenant out of a schema another tenant still uses no longer takes that tenant's login role away.
- `InMemoryJobQueue`: cancelling a job that waits for a full `JobLimit` no longer strands the jobs behind it. Before, the freed seat went to the cancelled job, so the next one waited until another job of that key ran, or forever.
- `hmac_auth::sign_now` gives every request its own date, with nanoseconds. Before, two equal requests signed in the same second had the same signature, and a server with a nonce store refused the second one as a replay.
- Shared Microsoft SSO: a tenant override without `allowed_idp_tenants` keeps the provider's directory pin, so its emails stay verified. Before, every first sign-in through such an override, and every sign-in under its `allowed_email_domains`, was refused as `email_unverified`.
- Central SSO: a sign-in begun under the path prefix of a tenant that also has its own host is handed back to the apex it began on. Before, it went to the tenant's host with the prefixed path, so it never finished.
- The admin's tenant pages keep to the row scope and object permissions of `rustango_orgs`.
- A purge checks the databases an app's setup made as it checks the tenant's own, before it changes anything, and drops them after the tenant's own database. It ends the tenant's sessions in them, and on MySQL and MariaDB takes back every grant on them; so does a failed setup's undo.
- A database that a stopped setup may have left is named in the purge's report and run, never dropped. `create_database` asked again grants the rights again, and makes a database that is gone.
- A purge waits for a running setup, and a setup for a running purge.
- A run that died before the tenant's row existed no longer keeps its slug or its database: the next run for that slug drops it, also when databases get random names. A database that any tenant's URL may name is never dropped there.
- The provisioning webhook answers 403, not 500, when no slug is free, and 503 when a database is in use, so a sender repeats only what can work later.
- A slug made from a name skips slugs of open runs and names the schema or database checks refuse; a webhook retry whose slug was taken makes a new one.
- `slug_from_name` folds decomposed accents (`e` + U+0301), Vietnamese and dotted letters, through `text::slugify`.
- `on_first_admin` gets `FirstAdminRequest::is_rerun` on a resume, and the app's admin gets an audit entry.
- `ensure-tenant-roles`, plain, `--check` and `--adopt`, counts the databases an app's setup made with `create_database` as the tenant's own. Before, it refused every tenant that had one, and told you to revoke the grant the app needs.
- A tenant whose create was killed part way can be finished: `--resume` and the run page work one hour after the last step, without a restart. Until then they say so, and an activation is refused. Before, `--resume` answered "already exists", and an activation put a half-migrated tenant live.
- A double click on **New tenant**, in the console and in the registry admin, makes one tenant. Before, with only a name filled in, the second click made another one, `acme-2`.
- Admin: **Save and continue editing** opens the edit form again, not the detail page.
- Admin: a filter chip for rows without a value says "no value", not "1" or "Yes". A page past the end shows the last page, and an empty filtered, dated or trash list no longer says that the table has no rows.
- ViewSets: a `PUT` found by `lookup_field`, or with `upsert_on_put()`, answers a `400` when the body names another key than the URL, as the docs say. Before, it renamed the row, or ignored the key. See UPGRADING.md.
- Admin: a save keeps the line breaks of text in a one-line field, and the outer spaces of an email or URL field, in the form and in inline rows. Before, the browser dropped them and an untouched save stored that.
- Admin: a refused form asks for a typed password again. Before, the field came back empty and the next save kept the old password without a word. A slug typed by hand stays after a refusal too.
- Admin: a form no longer offers staff what the save refuses: blank inline rows without `add`, Delete boxes without `delete`, and "Save and add another" without `add`.
- Admin: a refused duplicate names the fields by their labels and marks them, also for a key of several fields and in inline rows, where the message names the row too.
- Admin: an untouched save no longer changes a stored colour that is not `#rrggbb`, or a number outside its slider. A ticked "Keep" box holds the value until you pick a new one.
- A tenant whose create failed or still runs cannot be put live by setting `active` in the registry admin or through a REST API over `rustango_orgs`. Before, only the console and the CLI refused it.
- While a tenant's database is down, its sign-in, admin and logout pages and the `/api/auth` routes answer 503 with `Retry-After`, as the app's own routes do. Before, they answered 500.
- A display name or path prefix longer than its column is refused before a tenant's database is made. Before, the database was made and dropped again, and the error did not say why.
- A slug made from a name skips one whose default host another tenant already has. Before, the create was refused.
- `migrate-tenant-storage` checks that `pg_dump` and `psql` run before the tenant goes offline. Before, a missing tool was found only after the drain wait.
- A new tenant's row and the link to the run that makes it are saved together, so a create killed at that point can always be resumed.
- Admin: a bulk action goes back to the same list, with its filters, search, order and page. Before, it dropped them.
- Admin: "Delete selected" first asks on a page of its own and says how many rows go, also without JavaScript. A script that posts the action itself is not asked.
- Admin: a row whose text key is `new`, or starts with `__`, opens and saves; its links led to the admin's own pages. The keys `.` and `..` are refused on create, as a browser drops them from a URL.
- Admin: a foreign key that the database refuses marks its input. SQLite does not say which key it was, so there only a model with one foreign key gets the mark.
- Admin: an inline panel offers no more blank rows than `max_num` leaves.
- Admin and operator console: a refused sign-in keeps the username.
- The admin home no longer says "Audit Off" to a user who may not read the audit log. The line now shows only to a user who may.
- A new project no longer holds references to rustango's own issues in its `docker-compose.yml` and `config/prod_settings.toml`.
- `cargo rustango new --rustango-path ../rustango/crates/rustango` writes a relative path into `Cargo.toml`. Before, it wrote an absolute one, which breaks on another machine.
- `TenantPools::ddl_pool(org)` always returns a pool of its own. Before, a PostgreSQL or MySQL tenant with its own database got the pool its requests share, so closing it broke them until the next restart. See UPGRADING.md.
- A file upload form passes the CSRF check with `{{ csrf_input | safe }}`, without JavaScript, when the token comes before the file. Before, it always got a 403. The check reads at most the first 64 KiB and never holds the file in memory.
- Saving an edit form in the admin no longer undoes another user's change. Only the fields you changed are written, as in inline rows, also on tables made at run time and on tenant users. If both of you changed the same field, the last save wins. A save without a change writes nothing: no audit entry, signal or hook call. Before, a form opened before a sale put the old stock back. See UPGRADING.md.
- The operator console's tenant form and shared single sign-on form write only the fields you changed too, and their audit entries name only those.
- `create-user` and `create-superuser` say that the username or the email is taken. Before, they printed the database's error.
- A form or JSON body over the size limit is refused in plain words. Before, the page said "Failed to buffer the request body".
- The admin home page lists tables made at run time, as the side menu does.
- A read-only date and time in an admin form is no longer cut off.
- `TenantQueue` is `Clone`.
- The login session of an app's own users works without the `sso` feature: `tenancy::member_session` has the cookie, `CurrentMember` and `logout`. The names in `tenancy::member_auth` stay.
- The example of the `querystring` template filter no longer gives a link with two question marks.
- An SSO invite for a whole domain cannot be saved without "Max uses" from the edit form any more. The check read only the fields that changed, so it missed the domain.
- A form over the size limit behind the CSRF check is refused in plain words too.
- `create-user` names the username or the email only when that is what clashed. Another unique key, or an error of the primary key, prints the database's own error.
- `member_session::mint_cookie_for` makes a member's session cookie with the right path for a path-prefix tenant. `mint_cookie` always used `/`, which `logout_at` does not clear there.
- Two sign-ins at the same moment with an old password hash both work. Before, the second one was signed out at once.

## [0.98.0] — 2026-12-21

### Breaking changes

- `PgEventBus::connect` is gone: use `connect_postgres(&pool, EventChannel)`, which names the app and can also read a previous secret. It uses another channel on the wire. See UPGRADING.md.
- `Secrets::require` returns `SecretsError::NotFound` for a missing secret, not `Backend`. `SecretsError` gains `NotFound`, `Invalid`, `Denied` and `Unavailable`, so a backend can say why a read failed.
- `AzureIdentity` moved from `rustango::storage::azure` to `rustango::azure`; `AzureIdentity::workload_identity_from_env()` returns `AzureAuthError`; its variants are `#[non_exhaustive]` and built with `client_secret(..)`, `workload_identity(..)` or `user_assigned(..)`. See UPGRADING.md.
- The structs behind the `register_*!` macros are `#[non_exhaustive]` and built with `new`, so they can gain options after 1.0; an `AdminDerivedField` hook takes one `DeriveContext`. The macros are unchanged. See UPGRADING.md.

### Changed

- A dead job keeps its `max_attempts`, and a new `budget` column on both job tables holds the original number of runs, so every retry gives that many again.
- `purge_failed_jobs` deletes by key in batches of 500, so it no longer deadlocks with a retry on MySQL.
- Boot indexes on PostgreSQL are built `CONCURRENTLY` on a table with rows, one boot at a time, and an invalid one is rebuilt.
- S3 and Azure storage errors from a failed request no longer contain the request URL, which can carry a signature or SAS token.
- Azure storage on Entra ID: a token living five minutes or less is cached, not fetched for every call, and callers that get a 401 at the same time share one new token. A managed identity's token request never goes through a proxy.
- A `DbTx` dropped without `commit` or `rollback` is rolled back by the release ping and its connection kept, so an in-memory or attached SQLite database on it survives; a failed rollback, or a commit or rollback cut off mid-exchange, still closes it.
- Tenant pools never create a missing SQLite file, even with `mode=rwc` in the URL or `url_template`: a purged tenant gets `TenancyError::DatabaseMissing`, not a new empty database. Provisioning and a migration run of a registered tenant still create the file; `dbmigrate` reads (`apply --plan`, `status`, `check --drift`) and the console's connection test no longer do, `status` and `check --drift` report `database file missing`, and `apply --plan` still lists what the new file would get.
- `PgEventBus` is now an alias of `ClusterEventBus`, and `BusError` exists without the `postgres` feature.
- A server waits, up to five seconds, for the locks and permits its last streams and jobs drop, so an MCP stream's cluster seat is free at once after a deploy, not after 90 seconds.
- `DatabaseCache` purges expired rows in the order of their expiry, so a batch no longer sorts the whole backlog.
- A dead worker's job limit seat in a queue no other process here runs is freed after at least five minutes, so a worker with a short `reclaim_stuck_after` does not free the seats of slower ones.
- `grant_skill` and `revoke_skill` run in one transaction and notify after the commit, so a rolled back grant tells nobody.
- A tenant whose job gate stays busy is asked less often: 50 ms, growing to half a second.
- A managed identity's token URL must be `https`, or `http` to a loopback or link-local address. Another `http` host is refused, as the login URL already was.
- An email address may hold any non-ASCII letter or symbol before the `@`, as `email_address` 0.2.10 and RFC 6531 allow; the mail doubles and email form fields follow. Non-ASCII spaces and control characters stay refused.
- JSON from a request is refused by size before it is parsed: 64 MiB for a form field or an MCP message, 1 MiB for the provisioning webhook, 4 KiB for a geometry. The body limits you set still apply first.

### Performance

- A request that takes the tenant (`Tenant`, `TenantScope`) from a cached pool no longer allocates room for the code that opens one, in builds with the `postgres` feature.
- Typed fetches decode the model's columns by position when the SELECT writer put them first, and on PostgreSQL and MySQL check column types once per result set, not per cell (row decode about 2x faster on PostgreSQL, 1.8x on MySQL). Projections, raw SQL and wrapped selects still decode by name.
- MySQL: the catalog lookups migrations make for one table (its indexes, foreign keys and columns) read only that table. Since 0.95.0 they read every table on the server, so with one database per tenant each new tenant slowed every migration.

### Added

- Admin: a Jobs page at `/__jobs` lists waiting, running and dead jobs of the admin's database, with retry, cancel and delete. Four codenames guard it (`rustango_jobs.view`, `view_payload`, `manage`, `delete`); sealed payloads are never opened, and the audit log keeps only the error's length and hash. `ProtectedJob` keeps a job type from being cancelled or deleted there; `AdminViewCtx::job_url` links to a job. A retry keeps the job's id, queue, unique key and limit. See UPGRADING.md.
- Jobs: `run_history(RunHistory::new())` on `DatabaseJobQueue` and `TenantJobs` records every run that ended: due, started, finished, execution time and result, in the database that holds the job. Off by default, and off adds no statement. A row that cannot be written never changes the job. Read it on the Jobs page's new History tab, or with `runs`, `last_runs` and `run_summary`; `JobState` gains `Finished`.
- Jobs: old runs are deleted by age in small steps (7 days for good runs, 90 for the rest), and `purge_failed_after` does the same for dead jobs. `HISTORY` and `HISTORY_ERRORS` on a job type limit what it records; a sealed job's error is stored as a length and a hash; `forget_runs` blanks the errors of one job.
- Jobs page: a running job shows when it started, and the page says how long the oldest waiting job has been due. A read for the list stops after five seconds on PostgreSQL, MySQL and MariaDB.
- Schedules: a schedule's page lists its last 20 runs with start, end, execution time and result, also the ones that started nothing. `keep_runs` sets how long they stay (90 days).
- `make:worker` writes a queue with the run history on.
- Schedules: the schedule page links its last job to the Jobs page, and the clock job cannot be cancelled or deleted there.
- ViewSet actions: `detail_action` and `list_action` add routes that get a row or a queryset only after the codenames, scopes and object-permission hooks passed; `DetailCtx::in_tx` locks and checks the row again. `RouteAction` sets codenames, a throttle, the object-permission hook and the OpenAPI body shapes; `ViewSetThrottle::with_actions` limits all actions without a rule of their own, each method with its own count. A misspelt hook name does not mount.
- `ViewSet::nested_under(Nested::new(..))` serves rows under one parent row; the parent is checked first by one query, and the foreign key is pinned.
- `ViewSet::bulk_destroy(max)`: `DELETE` on the collection deletes many rows by key in one transaction, all or nothing unless `WriteHooks::missing_on_bulk_delete` answers `OnMissing::Skip`. A parent and a child its cascade deletes may go together.
- `ViewSet::openapi_paths` describes actions, bulk delete, the parent key and its `404` on nested routes, lookup fields, `upsert_on_put` and singletons.
- `testkit::secrets::password(label)` and `key(label)`: random secrets for tests, the same for one label during a run, so no test writes one in its source.
- `QueryCounter::transactions()` counts the transactions a test began.
- `#[serializer(computed_batch = "fn")]` fills a field for every row a ViewSet renders with one async call, so a count per row costs one query per page.
- `#[serializer(many(writable))]` on a list of keys stores many-to-many links with their row: the difference only, in the row's transaction, each new key checked against the target's scopes, `"view"` hook and `related_filter`. Hooks read it with `WriteCtx::links`.
- `TenantJobs::queue(QueueLimits::new(QueueName))` runs named queues per tenant, each with its own per-tenant places and worker cap; `TenantQueue::queue(name)` dispatches there, and follow-ups stay in it.
- Job limits over every process: `TenantJobs::per_tenant_cluster(n)` and `Dispatch::limit(JobLimit)`, counted from running rows and claimed through the tenant's `rustango_job_gate`. `DatabaseJobQueue` and `InMemoryJobQueue` honour limits too. A limited job is not starved by a free backlog, a dead pod's seat is freed in any queue, and an idle poll of a table without limited rows costs one statement, as before.
- `Cli::mcp_events(McpEvents::new())` tells an agent's open MCP streams in every process when a skill is granted or revoked or gets new tools, also from `manage grant-skill`: one row in the tenant's `rustango_events`, in the change's transaction. Off by default; a second call with other secrets is an error.
- `RUSTANGO_MCP_SSE_PER_AGENT_CLUSTER` caps an agent's open MCP streams over every process, counted in the shared cache. While the cache is down the per-process caps apply, with a warning.
- `ClusterEventBus::table` carries `KeyedEventBus` events between processes on any database, through the `rustango_events` table: polled once a second, only while someone listens, sent with the `atomic` block, signed, and scoped to one tenant or the app. An `EventChannel` holds the scope, name, capacity and secrets; rows are purged after ten minutes, also when nobody listens. `run-workers` refuses a bus on the tenant registry (`BusError::InRegistry`). `manage createeventstable` makes the table without `migrate`.
- `RetryPolicy` takes a random part of up to half off each backoff, so clients that failed together do not retry together.
- `AzureConfig::sas(account_url, token, container)` signs every Azure Blob call with a SAS token. The URL must be `https`, `Debug` hides the token, and presigned URLs are refused, as they would hand out the app's own SAS.
- `Storage::list(prefix, after, limit)` pages through files on `LocalStorage`, `InMemoryStorage`, `S3Storage` (ListObjectsV2) and `AzureBlobStorage` (List Blobs); a backend an app writes answers that it cannot list. `ObjectMeta` gains `etag`, `last_modified` and the object's own `metadata`.
- `rustango::azure::AzureCredential` (feature `azure-identity`) gets Entra ID access tokens for any Azure service: one cached token per scope, shared by clones and concurrent callers, renewed before it ends, and dropped after a 401 with `refused`. `AzureIdentity::from_env()` picks workload identity or the managed identity. `AzureConfig::with_credential` lets storage share it.
- JWT: `encode_claims` / `decode_claims` sign and verify your own claims struct; `Claims::from_typed` and `Claims::to_typed` do the same for key pairs and JWKS. Every check runs on the token's claims first.
- `jwt::Validation::allow_expired()` reads a token whose `exp` has passed (logout, "link expired" pages). Off by default; signature, algorithm, `nbf`, `iss` and `aud` are still checked.
- `sql::atomic_retry(&pool, RetryOptions::new(3), ..)` runs an `atomic` block again when it lost a deadlock, a serialization failure or a lock wait, with a jittered pause. Inside an open block it runs once. `ExecError::is_transient()` is public.
- `sql::raw_query_rows` reads raw SQL without a struct: typed `SqlValue` cells and the column names, also for an empty result. `sql::raw_insert_id` returns the new row's id on every backend.
- `core::funcs::now_plus_secs(n)`: "now plus n seconds" by the database's clock, for leases; `Dialect::utc_now_plus_secs_sql` is the raw SQL form.
- `HttpClientBuilder::client_credentials(ClientCredentials::new(..))` signs an app's calls with an OAuth2 access token: fetched through the egress checks, shared by concurrent callers, renewed before it ends, and never logged. `HttpError::Token` says why there is none.
- `RetryPolicy::retry_if(..)` chooses by status and headers which answers `HttpClient` retries. A POST still retries only with `send_with_retry(true)`.
- `ViewSet::envelope(Envelope::new("data").field("status", "success"))` puts every success body in one outer object, also in the OpenAPI document. Errors stay outside.
- `ViewSet::page_size_param("per_page")` renames the page-size query key, in the OpenAPI document too; `PageLinks::page_size_param` does the same for next and previous links.
- A serializer per ViewSet action: `list_serializer`, `retrieve_serializer`, `create_serializer` and `update_serializer`, with `serializer` for the rest. A write answers with the retrieve one, and a list loads only the relations it shows. `ViewSet::openapi_schemas("Post")` gives one named schema per shape.
- `SerializerContext::header`, `query` and `extension` let a `context` method read the request, never its `Authorization` or `Cookie`.
- `ViewSet::unpaged(max_rows)` sends a short list at once. More rows than that is a `400`, never a list with rows missing.
- `ViewSet::write_hooks` runs your code before and after each create, update and delete, in the row's transaction: read the old row, change a value, write other rows, stop the write. What a hook stores is checked again, a deadlock repeats the write once, and `ctx.after_commit(..)` runs work once the row is saved. `ViewSet::hook_timeout` sets the time limit, 10 seconds by default.
- `#[serializer(validate_in = "fn")]`: an async check of a ViewSet's body in the write's transaction, so it can ask the database.
- `ViewSet::lookup_field("slug")` names rows in the URL by a unique field, matched exactly on every backend; `Location` uses it too. New `Op::ExactEq` compares text byte for byte where MySQL's collation would not.
- `ViewSet::upsert_on_put()`: `PUT` on a missing key creates the row, with the create codename and rules; two racing creates end as one create and one replace.
- `ViewSet::singleton()` serves the one row the filter backends leave at the prefix itself (`GET`, `PUT`, `PATCH`), such as `/api/me/settings`.
- `JobCtx::enqueue` queues a follow-up where the job came from: the same queue, and on a tenant worker the same tenant. Inside an `atomic` block on `JobCtx::pool` it joins the block, and a worker wakes after the commit. `pool` is `None` on the in-memory queue.
- `Cache::delete_if` and `Cache::touch_if` delete or extend a key only while it still holds the expected value, in one atomic step on every built-in backend. `DistributedLock` releases with it, so a slow holder never frees the next holder's lock.
- `DistributedLock::acquire(name, ttl, wait)` waits for a taken lock, with growing random pauses. Its error tells a timeout, a cache outage and a call inside an `atomic` block apart.
- `cache::semaphore::Semaphore` (and `CacheScope::semaphore` per tenant) lets at most N holders in at once, over all pods. A permit is renewed while held, `permit.lost()` tells you to stop, and a crashed pod's permits end after their `ttl`.
- `cache::StampedCache` (and `CacheScope::stamped` per tenant) keeps built values in memory and checks a small shared stamp at each read. `invalidate` makes every pod load again, after the commit.
- `migrate` creates the `DatabaseCache` table `rustango_cache` in the single database and in every tenant, never in the registry, so a tenant's cache, locks and permits work without setup, also for a schema tenant's own role.
- `run-workers` refuses to start when the shared cache is a `DatabaseCache` in the registry's database: workers use only the tenants' databases.
- `run-workers --probe-addr <addr>` (or `RUSTANGO_PROBE_ADDR`, `[workers] probe_addr`) answers `/health` and `/ready` for a worker-only deployment, also while it waits for migrations. `/health` fails when the main loop or the tenant job supervisor stops turning. Off by default. `HealthRouter::live_check` makes `/health` fail when your own check says the process no longer works.
- `tenancy::add_skill_tools` adds tools to an existing MCP skill: only the missing ones, all or none, and it tells the tenant's open streams after the commit.
- `--all-tenants` runs an app or crate command once per active tenant, beside `--tenant <slug>`. A failing tenant does not stop the others; the command then fails and names each one. See UPGRADING.md.
- `manage::ArgSpec` reads an app command's arguments as the built-in verbs read theirs: switches, options (`--days 3` or `--days=3`) and positionals. Unknown flags are refused; `--help` prints the usage. Built-in verbs accept `--flag=value` too.
- `Cli::tenant_tasks(|pools| ..)` hands your own background tasks the server's tenant pools as a `TenantPoolsHandle` (`for_each_tenant`, `with_tenant`, `active_tenants`), in `run-server` and `run-workers`. `CommandContext::tenant_pools` gives app commands the same handle.
- `Cli::on_tenant_migrated(|tenant| ..)` runs your function on each tenant after its migrations succeed, also while a new tenant is provisioned: schema and database mode, engine v1 and v2. It runs again on every later run, so make it safe to repeat. A failing hook fails that tenant (`TenancyError::MigratedHook`) and the others go on.
- `MetricsRegistry::gauge(name, labels)`: a number that goes up and down (`set`, `inc`, `dec`), with labels as counters have, in the `/metrics` output.
- `[mail] allow_recipients = ["ada@example.com", "*@example.com"]` limits who mail may go to, for a test server with live data. Anyone else in To, Cc or Bcc refuses the whole message (`MailError::RecipientNotAllowed`); `[]` refuses all mail, unset means no limit. `RecipientAllowList` puts the same limit on a mailer you build yourself.
- `prune --batch <N>` and `PruneOptions::with_batch` delete old rows N at a time by primary key, each batch committed on its own; Ctrl-C or SIGTERM stops after the running batch and the total is reported. `prune_each_batch` calls you after each one. Without a size a model is still one `DELETE`.
- `TenantJobs::on_tenant_ready` runs a hook for each tenant once its job tables are ready, also for one created while the workers run. A failing hook is retried with backoff and holds up no other tenant.
- A custom admin view can render its page inside the admin's frame and ask what its user may do: `AdminViewCtx::from_extensions`, then `render(AdminPage)` and `holds(table, codename)`. The request carries one only after the view's own gate. `AdminHtml` escapes text and takes markup only through `trusted`.
- `#[rustango(access = "own_pages")]` closes the admin's generic pages, ViewSets and template views for a table, superusers included, and leaves it to the custom admin views registered on it, which may then take the generic paths (`""`, `"new"`, `"{id}"`). Its permission codenames work as before, also for admin-staff logins.
- `AdminViewCtx` tells a custom view whether the table is read-only, whether the user may read the audit log and whether it answers for a tenant; `TenantJobs::on` takes it.
- `DatabaseJobQueue::states` tells where stored job ids stand: waiting, running or failed, with the error. With the run history on it also says `Finished`, so code that reads "no entry" as "done" must accept both.
- `PgJobQueue::pool`, `TenantQueue::pool` and `TenantQueue::tenant` tell where a queue keeps its jobs and for whom, so an add-on can write its own rows and queue a job in one transaction.
- New workspace crate `rustango-schedules` 0.1.0, on crates.io: interval and cron schedules kept in the database, with time zones, seeds from code and run now, one start per period however many servers run. Single database and per tenant. With its `admin` feature the admin gets pages to see, add, edit, switch, run and reset them, each action by its own permission and in the audit log.
- Queries on a pool or a pooled connection read the driver's rows directly, without a second stream around them.
- `InsertQuery::table_lock_wait(limit)`, also on `UpdateQuery`: one statement stops waiting after `limit` for a table an `ALTER TABLE` or `LOCK TABLES` holds, on MySQL and MariaDB. PostgreSQL has no such limit and refuses it; on SQLite it does nothing.
- Library chains: `Library::sync_on` asks the server first, and on one without engine v2 (MariaDB) writes only the marker and sets `SyncReport::server_v1_only`.

### Fixed

- `dumpdata` works on a single database built with the `tenancy` feature: it skips the framework's tables that such an app never makes. Before, it failed on the first one.
- `cargo rustango new --features` offers `azure-identity`.
- The example `tenant_user_extension` builds on SQLite and MySQL too.
- `cargo rustango new`: the development image (`Dockerfile.dev`) no longer runs as root. An older project that copies it needs `docker compose down` and new `cargo-*` volumes once.
- A `Serializer` with a `TextEnum` field compiles with the `openapi` feature and lists the enum's names; so does one with no required field. Before, both were compile errors.
- On a narrow screen the last row of the admin Details card no longer shows a short stray line under its label.
- On a narrow screen the first value of an admin list row lines up with the others, and a list without checkboxes keeps no empty gap on the left.
- Admin forms are no longer 8 px wider than the window on a desktop: the save bar ends where the page does.
- The admin sidebar shows a model's `verbose_name_plural`, else its `verbose_name`, as the home page does. Before, it showed the Rust struct name.
- JWT: a token with an `nbf` is refused while the system clock cannot be read; before, `allow_no_exp` skipped that check.
- Engine v2 fills each tenant's content types and permission codenames after its migrations, as engine v1 does; before, `GenericForeignKey::for_target` failed in a new tenant. `seed-permissions` now also adds missing content types.
- `dbmigrate make` works when a model adds a foreign key to another column of a framework table the project already points at; it declares just the new column. Before, it failed with "already exists".
- Engine v1 on PostgreSQL and SQLite no longer skips a new index whose name another index already holds; the migration fails naming it, as on MySQL.
- A database job queue hands a job it has no handler for back at once, with no attempt spent, and leaves that job type to other workers. Before, the row stayed locked for five minutes at a time.
- `TenantJobs` runs a delayed job when it is due. Before, the jitter on every wait could start it up to 10 % of the wait late.
- A database job queue tries the write that ends a job again (for up to 2 s) when it fails. Before, one failed write left the row locked and the finished job ran a second time after the reclaim.
- A custom admin view in a tenant's admin gets the server's `Extension<TenantJobs>`. Before, the tenant router dropped it, so the view could not queue a job for its tenant.

### Documentation

- Serializers page (all locales): `#[serde(rename)]`, `skip` and `skip_serializing_if` do work on serializer fields; the page said they were ignored.
- German, French and Spanish pages now carry the sections that were English-only (raw `_on` calls, in-list limits, password hasher chain, passkeys, session owners, API key ids, security-store warnings, two-tenant tests, CSP for WASM, sign-up approval and more); doc comments no longer cite old issue numbers.
- Two new pages (all locales): running rustango on actix-web, and tuning its speed on axum.
- Speed page (all locales): load many rows with one `is_in` query instead of a query per id.
- Dynamic models (runtime models) have a full guide with a complete example, and the README, the models and ORM guides, common tasks, the glossary and the cookbook now lead to it.
- Release notes in plain words for 0.96.0, 0.97.0, 0.97.1 and 0.97.2.
- For AI agents: a short card per feature in the crate's `agents/` folder, the index `llms.txt`, and the page "Using AI agents with Rustango". The examples on the cards run as doctests.
- README: `email-smtp` and `csrf` are on by default or with `batteries`; `dyn_models` and `http2` are in the feature table.
- New page "Architecture": the layers of an app, the job of each one, where your code goes, what the structure asks of you and what it gives you. Its example is compiled and run.
- Getting started, the deploy step: it sets `JWT_SECRET`, makes the secrets once, creates the first admin on the server, and shows how to use your own Windows computer as the server.
- Roadmap: 0.99.0 is on it, and features that shipped since 0.95.0 are no longer listed as planned.
- New page "Recommended add-on crates" (all locales): the sign-in provider and the CMS, and which Rustango version each one needs.

## [0.97.2] — 2026-12-19

### Performance

- A signed-in request reads its session and its user's revocation generation in one statement, not two; `DatabaseCache::get_many` is one statement.
- SQLite memory statistics are off on every rustango SQLite pool, also one opened before `configure_pools` (plain `Pool::connect`, a cache pool opened early).
- The `Cli` middleware stack makes 51 fewer allocations per request (88 to 37 on `GET /plaintext`) and uses about 10 % less CPU: its layers share two `Router::layer` calls, and the error format, Host check, HTTPS redirect and real-IP layers no longer box per request. Headers, CSP and error bodies are unchanged.

### Fixed

- `dbmigrate make` (and `make --check`) after `dbmigrate adopt` no longer plans an `extern_table` for a framework table such as `rustango_users` and fails with "already exists" when a model has an FK to it. Adopted checkpoints work as they are; no re-adopt needed.

## [0.97.1] — 2026-12-18

### Documentation

- New page "Coming from Laravel" (all locales): each Laravel concept next to its Rustango one; linked from the getting-started and why-rustango pages.
- Migrations page (all locales): engine v1 on PostgreSQL drops a referenced table with `CASCADE` and loses a project table's foreign key without a warning; use engine v2 or drop that foreign key first.
- Account flows page (all locales): a complete single-database example of password reset, email verification and magic link, with routes, mail and the mount line.
- Common tasks page (all locales): rows for email verification, one-time codes, S3 uploads from the browser and finishing a password reset, linking to the pages that hold the code.
- Models page (all locales): the custom column types section (`Cast`, `CastValue`, `EncryptedString`) now says how the derive finds a cast; a test covers the custom cast example.
- Testing page (all locales): a complete `test_pool()` (in-memory SQLite plus `apply_all`) and a signed-in test for a single-database app; getting-started Step 16 uses it instead of the development database.
- Getting started (all locales): Step 15 shows the whole `main.rs` with the commented `with_trusted_proxies` line explained; Step 18 deploys the built binary, the generated Dockerfile or a systemd unit instead of `cargo run` on the server; the SQLite note covers `cargo test`.
- HTML views page (all locales): a single-database section (where the pool and Tera come from, `templates/`, the `main.rs` mount, a hand-written create handler with the signed-in author), and a pager that keeps search and filters through `prev_page_url` / `next_page_url`.

## [0.97.0] — 2026-12-18

### Breaking changes

- rustango has its own connection pool (`sql::DbPool`, with `PgPool` / `MySqlPool` / `SqlitePool` and `*PoolOptions`, `DbConn`, `DbTx`) over sqlx's drivers. A connection goes back without sqlx's release ping, which doubled every query's round trips. One whose query was cancelled mid-exchange, or whose transaction was dropped open, is closed instead of reused; one dropped between rows is pinged, which drains it, then kept. See UPGRADING.md.
- `ApiError` fields are private; read them with `status()`, `code()`, `message()` and `details()`.
- `Expr::JsonPath` and `funcs::json_path` take a `JsonAs` instead of `as_text: bool`; its `String`, `Number` and `Bool` reads type a comparison. On PostgreSQL the path keys are inlined, so an expression index on the same path matches.
- The prod tier refuses to start with a per-process account lockout, an in-memory JWT revocation or impersonation store, or a `console`/`memory` mailer given to `Cli`; elsewhere they still run with a warning.
- An unknown path and a wrong method now answer with an error body (`Allow` kept on the 405), not an empty one; a panic 500, auth-gate refusals, the IP filter 403 and the admin Basic-auth 401 are JSON.
- SQLite pools under WAL commit with `synchronous = NORMAL`, skipping the per-commit `fsync`; `[database] sqlite_synchronous` / `RUSTANGO_DB_SQLITE_SYNCHRONOUS` override it. See UPGRADING.md.

### Added

- `manage run-workers` runs the job queues (`Cli::jobs`, `Cli::tenant_jobs`) and the scheduler without an HTTP server, single-database or tenancy. It waits for migrations and never applies them, logs a heartbeat on `rustango::workers`, and on SIGTERM stops the scheduler, then the queue(s), then runs `on_shutdown`; it never writes the registry. With nothing registered it fails with `WorkersError::NothingToRun`. `Cli::jobs` and `Cli::scheduler` are refused under tenancy (`JobsUnderTenancy`, `SchedulerUnderTenancy`); use `Cli::tenant_jobs`.
- `Cli::jobs(|init| ..)` builds the app's job queue on the serving pool once boot has migrated it; `runserver` starts it, gives handlers `Extension<Arc<Q>>` and stops it after the drain, before `on_shutdown`. `JobsInit` hands over the pool, mailer, settings and tier; errors are `JobsInitError`.
- `Cli::scheduler(|init| ..)` registers a `Scheduler` that `runserver` and `run-workers` start after the queue and stop before it; `run-server --no-scheduler` leaves it off.
- `Cli::mailer`, else `[mail] backend`: one mailer per process, given to handlers as `Extension<BoxedMailer>` and to `Cli::jobs`. `env::Tier` names the deployment tier; `Mailer::is_process_local` says a mailer keeps mail in the process.
- Sealed job payloads: `const PAYLOAD: PayloadCodec = PayloadCodec::Sealed` stores a job's payload encrypted under `RUSTANGO_SECRET_KEY`, bound to its name, queue and tenant. Queued emails are sealed. `reseal-jobs` re-seals after a key rotation; `check --deploy` warns while rows need the old key.
- `ViewSet::strict_bodies(true)`: a create, update or PATCH body (JSON or form) with an unknown or read-only top-level key answers 400 naming each key. Off by default.
- One error format for framework responses: `Cli::error_format` / `AppBuilder::error_format` / `server::Builder::error_format` or `[errors] format` picks `Rustango` (default), RFC 7807 `ProblemDetails` or a custom `ErrorRenderer`. Unknown paths, wrong methods, rejected bodies, rate limits, CSRF, auth gates, the IP filter, timeouts, panics and every `ApiError` use it; an app's own bare responses and fallback pass through.
- `rustango::http::{Json, Form, Query, Path}`: axum's extractors with rejections in the error format; `ErrorFormatRouterExt::error_format` mounts the renderer on your own router.
- `rustango::http::Json` is also a response: the same bytes as `axum::Json`, written into one buffer; a serialize error is a 500 in the error format.
- JSON key-path lookups: `filter("data__user__age__gte", 18)`, typed by the value, with the same missing-key and null answers on every backend. `ViewSet::filter_json_paths` and `ListView::filter_json_paths` open listed paths to query strings, parsed to a declared type.
- `admin-staff`: non-superuser logins for the bare admin, limited by roles and per-user permissions in four tables of their own (system app `rustango_admin_staff`, which seeds a managed `staff` role). `Builder::console_access` picks who signs in, `Builder::staff_tables` opens admin-only tables to staff; a denial beats every role.
- `create-admin-role`, `grant-admin-role`, `revoke-admin-role`, `list-admin-roles`, and `create-admin --role`.
- `PermissionSource` and `set_grant_source` / `Cli::with_grant_source`: tenant users' codenames come from the app's own tables, instead of (`GrantSource::replace`) or with (`GrantSource::alongside`) the framework's. Superuser stays on the user row; a framework per-user denial wins.
- `clear-builtin-grants [<tenant>]` and `permissions::clear_builtin_grants` empty the framework grant tables under `replace`; `check --deploy` names each tenant (inactive ones too), or the single database, that still holds rows. Under `alongside` a grantor may grant what its source grants it; a framework denial still wins. `TwoTenants::assert_source_is_tenant_scoped` tests a source.
- `Actor::AdminUser` names a bare-admin session to object-permission hooks. `GrantRefusal::UnknownCodename` refuses a codename the admin does not know; the permission forms offer a picker.
- `[auth.jwt] issuer` and `audience` (and `auth_routes::Config::issuer` / `audience`, `JwtLifecycle` / `JwtBackend` `with_issuer` / `with_audience`): every token carries them and a token with another `iss` or `aud` is refused.
- `iss` and `aud` are reserved claim names; an empty `with_issuer` / `with_audience` is no value, as in `[auth.jwt]`.
- `GRANT ALL PRIVILEGES ON *.*` counts as `SUPER` for the engine v2 trigger/function check (`MV2-E038`), and every statement of a raw MySQL `up` is checked, not only the first.
- `batteries` includes `email-smtp`, so `[mail] backend = "smtp"` works in a scaffolded app.
- `sql::SqliteSynchronous` and `sql::SqliteCheckpoint` set SQLite's `synchronous` pragma and the WAL checkpoint in code, through `PoolTuning`.
- `PermissionSourceError` wraps a source failure that is not SQL as `TenancyError::PermissionSource`.
- `rustango::async_trait` re-exports the macro the crate's async traits need, so an app implements `PermissionSource` or `Cache` without its own `async-trait` dependency. Under `replace`, the admin's grant-table pages and 403s say permissions come from the app's permission source, and a missing permission is asked for there instead of as a role.
- Docs: the pool types and their defaults (database tuning), the error format reference with a custom renderer, before/after snippets in UPGRADING, and a benchmarks section for 0.96.0 and 0.97.0 against Laravel for Rust 0.4.0.
- Runtime models (`dyn_models`, in `batteries`): `DynModel` reflects a table, or checks a `DynModelSpec` against it, and runs the ORM on it: `DynQuerySet` lookups, strict `DynRow`s, typed JSON writes, `viewset`. `DynRouter` serves tables a resolver allows (`DynTables`, `DynSpecs`), with one 404 for refused names; it checks the caller (`DynAccess`) before resolving. Schema-mode tenants are always schema-qualified; every call checks its pool. REST writes refuse unknown keys, and a fractional decimal is sent as a string.
- JSON rows read a PostgreSQL `timestamp` as UTC and a MySQL unsigned integer in its field's type, instead of `null`.
- `CreateView`, `UpdateView` and `DeleteView` take a `register_url!` name as `success_url`: `.success_url("post-detail")` fills `{id}` / `{pk}` with the row's key and, on a create, `{field}` from the saved row. An unknown name refuses to mount.

### Changed

- `user_permissions` and the admin user panel list codenames in byte order on every backend.
- Under `GrantSource::replace` the framework grant writers, the admin's grant tables and the role verbs refuse with `GrantRefusal::ManagedElsewhere`; SSO role settings (`allowed_roles` included) and role landing rules are refused on save, `check --deploy` reports them, and role landing rules are skipped. `user_roles` and `user_roles_qs` return no roles.
- A failed permission read in the tenant admin answers 503, not 500.
- A write a scoped user may not make answers 403 naming `{table}.{action}` instead of a read-only page.
- A bare-admin sign-in the access rule refuses gets no session; the login form says why.
- The bare admin's login page shows a message for an SSO `?sso_error=` redirect.
- Both admins answer 403 naming `{table}.view` when a signed-in user may use the admin but not view a table it serves; unserved tables, admin-only tables other than the grant tables, and models without permissions stay 404. `AdminError::MissingPermission` is new.
- `ConsoleAccess` lives at `admin::access` (still re-exported at `tenancy::admin`), with `ACCESS_ADMIN_CODENAME`. The admin's 403 page says which permission is missing, or that only superusers may enter.
- Faster request path: the CSP nonce comes from a thread-local CSPRNG and is drawn only when read, security headers are parsed once at mount, and the security-header, CSP-nonce, request-id and panic-guard layers are plain tower services with no boxed future or service clone per request.
- The server builds its routes once instead of per request, the access log and request span are plain tower services, a disabled span reads no clock, and `Shutdown` costs one reference count per request.
- The server binary of `cargo rustango new` projects, and of the example apps, uses mimalloc as the global allocator through a `mimalloc` feature, on by default.
- SQLite's memory statistics are off by default, set once at boot by `configure_pools` (`sqlite_memory_stats` keeps them): each SQLite allocation took a process-wide lock, which made list queries wait on it.
- A file-backed SQLite pool checkpoints its WAL on its own connection: passive every second while over 4 MB, truncating past 64 MB (`sqlite_checkpoint_ms`, `0` = off), so steady writes no longer grow the WAL without bound. `journal_size_limit` is set under WAL.
- Tenant SQLite pools build their options like the registry pool: WAL, `synchronous`, the checkpoint.
- `inspectdb` maps column types with the same type map as reflected models: MySQL `enum` is `String`, `tinyint unsigned` is `i16`, PG domains and enums are refused with a TODO, and SQLite reads declared names (`BOOLEAN`, `DATETIME`, `UUID`, `JSON`) before affinity.
- SQLite no longer reads a double-quoted name that is not a column as a string: a query naming a dropped or renamed column fails with `no such column` instead of returning the name as the value. Raw SQL must quote strings with single quotes. See UPGRADING.md.

### Fixed

- m2m `set` on MySQL no longer fails with a duplicate key when a concurrent `add` commits the same link: its re-check is a locking read.
- A job queued inside a block on another pool wakes its worker after its own pool's block commits.
- `Builder::ledger` refuses a name only for engine v1's own tables; engine v2's longer table names are checked when its ledger is created.
- A project whose migration files decide the engine no longer reads `config/` for it, so a config that does not load fails only a project with no files.
- Adopt and a generation bump store a derived login's URL without its password, so a secret rotation no longer strands the tenant; `ensure-tenant-roles` and `--adopt` strip a password an earlier run stored.
- A `--server` create and its dry run derive the login from `TenantPools::login_secrets`, not only the environment.
- `ensure-tenant-roles` and `--adopt` refuse when another tenant cannot be read (its grants could not be taken back), and read every tenant once per run.
- Engine v2 refuses a pending MySQL `raw_sql` trigger or function (`MV2-E038`) before any statement when the binary log is on, `log_bin_trust_function_creators` is off and the login lacks `SUPER`, instead of failing midway with error 1419; the message gives the fix. Postgres and SQLite are unaffected.
- PostgreSQL `IN` lists of integers bind as one `bigint[]`, so a connection that cached the statement for another integer type no longer fails with "binary data has array element type".
- A SQLite table rebuild that drops an indexed column no longer re-creates that index, which became an index on a constant string.
- On SQLite, a migrate run keeps its beat file fresh while its first ledger beat waits behind its own long unit, so a booting app waits on it instead of calling it hung.

### Security

- `ConsoleAccess::AnyActiveUser` on a session-auth admin panics at `build()` on the prod tier.
- An admin request that reached a handler without its gate's grant acts as nobody to object-permission hooks, never as the open admin.

## [0.96.0] — 2026-12-16

### Added

- SSO signals `sso_signed_up` and `sso_signed_in` (`auth::sso::signals`), sent after the sign-up's real commit, each receiver on its own task; `set_signal_claims` picks the claims they carry.
- `auth::sso::hooks::set_pre_sign_up`: one hook that may veto an SSO sign-up inside its transaction; a veto, timeout or panic rolls it back as `Refusal::SignupHook`. `AdmitRequest::tenant` names the tenant.
- SSO sign-up with approval: `signup_approval = required` holds a new account inactive, without roles, until someone with `sso.approve_signup` approves or rejects it on the tenant admin's "Pending sign-ups" page; signal `sso_signup_decided`.
- `m2m(..., through = PostTag)` names a through model instead of a table: the model owns the table (an `id`, extra columns, its own queries), and the derive checks at compile time that its two ends cascade (to this model's key and to the `to` table), a unique key covers the link, and `add` can fill every other column; `make` / `check` check that the far end references the target's key.
- `testkit::two_tenants::TwoTenants` and `two_tenants_test!`: two migrated tenants of one registry holding different data, in database mode on every backend and schema mode on PostgreSQL, for cross-tenant tests. `ScratchDb` moved into `testkit::matrix`.
- `Tenant::for_test_pools` builds a test `Tenant` on every backend, not only Postgres; `TwoTenants::tenant` and `TwoTenants::host` use it. The tenant admin, auth flow, session, ViewSet and `TenantConn` suites now run on two tenants with their own databases.
- `ProjectEngine::of_project` and `migrate::project_root_of` are public, and `TenantScope::registry` / `TenantScope::session_secret` give the registry pool and session key on any backend, for library crates.
- Admin redesign, first part: a dark sidebar with a "jump to model" filter, a top bar with breadcrumbs and the theme button, page headers with actions, and a split sign-in page. Self-hosted fonts (SIL OFL) and inline SVG icons; no CDN.
- One token file (`styles/tokens.css`) holds every colour, light and dark, for the admin, tenant login, operator console and error pages; a test refuses a colour literal anywhere else.
- `admin::Builder::primary_color` and `[brand] primary_color` tint the admin. A light brand colour gets dark text on it.
- A toast confirms a create, save, delete or bulk action on the next page.
- The sign-in page lists facts from config (sign-in methods, two-factor, cookie flags, audit log) and never the version; the home page shows the version after sign-in.
- Changelist redesign: one sticky top bar with crumbs, title, row count, search and actions; sentence-case column labels, numbers on the right, bools as icons with a word, choices as badges, filter chips with a per-filter remove, a bulk bar, numbered pages with a row range, and phone cards.
- One theme for every built-in page (admin, tenant login, operator console, error, welcome and debug pages): `styles/tokens.css` holds colour, font, size, spacing, radius, shadow and z-index tokens, `styles/theme.css` the rules; a test refuses `<style>` or `style=` anywhere else.
- Default palette: dark blue buttons and sidebar, light blue and white surfaces; `[brand] primary_color` still overrides the accent.
- `[theme] css`, `admin::Builder::theme_css` and `rustango::theme::set_css` load a project stylesheet after the theme on every built-in page.
- Change form redesign: a six-column field grid sized by field type, human labels, an "Optional" marker, read-only values in a locked well, switches for bools, an error summary, a Details side panel, and a sticky save bar with Delete and an unsaved-changes hint. Inline formsets are cards with a row count and a trash toggle; the detail page gets the same side panel.
- Admin home: project models first as tiles with View all / Add, the framework's own tables folded below (and folded in the sidebar), plus a "This instance" card. No per-table row counts.
- Confirmations (delete, audit cleanup) open a `<dialog>` instead of the browser prompt.
- A mounted admin answers `/admin/` with a 308 to `/admin`, keeping the query.
- `admin::Builder::count_cap(n)` (default 10 000): list and audit totals read at most `n + 1` rows.
- Library chains: a library crate ships engine v2 files, and its sync command writes them into `<app>/migrations/` with a `library.marker` file (`migrate::library::Library`, `register_library!`).
- A library's folder is its own: `make`, `squash`, `rebase` and `merge` refuse it, and every load refuses files that differ from the marker. `make` and `check` refuse to create a linked library's tables until its sync command has run.
- A project file that changes a library's table is refused; `adopt` leaves a library's tables to its chain.
- `jobs::TenantJobs` runs job workers for every active tenant under one budget per process: each tenant's jobs run on its own pool, new or reactivated tenants get workers without a restart, deactivated or parked ones pause. Start it with `Cli::tenant_jobs`, `server::Builder::tenant_jobs` or `TenantJobs::start`; dispatch with `jobs.on(&tenant)` or `jobs.for_org(&org, &pools)`.
- `JobCtx::tenant` names the tenant and pool a tenant worker runs the job on, and `JobDeadLetter::tenant` the dead job's tenant.
- `tenancy::logins`: the types for tenant logins on every backend: `LoginDeriver` (with `LoginScope` and `LoginGeneration`), `TenantLogin`, `TenantUrl` and `LoginError` (`TenancyError::Login`). A database scope hashes its server too, so same-named databases on two servers get two logins; `TenantUrl` refuses query keys that re-route the login (`user`, `dbname`, `host`, …).
- `TenantPools::login_secrets(LoginDeriver)` on every backend; schema roles derive from their org's `login_generation`.
- `Org.login_generation` (default 0) rotates one tenant's derived login password; the `rustango_orgs` fingerprint includes it, so other pods rebuild that tenant's pools. It is read-only in the admin and the operator console.
- `ConsoleAccess` (`TenantAdminBuilder::console_access`, `server::Builder::admin_console_access`): `AccessAdmin` (default), `SuperusersOnly` or `AnyActiveUser`. A password or SSO sign-in that lands on the tenant admin without access gets no session and a refusal on the login page (with the tenant's `access_denied_message`); one that lands on an app page keeps its session. `AuthFailureReason::NoAccess`, SSO audit rule `console_access`.
- Two-factor sign-in for tenant users (`totp`): enrol at `RouteConfig::account_totp_url` (`/account/totp`, `[routes] account_totp_url`); password and SSO console sign-ins then ask for a code at `{login_url}/totp`, and the JWT login takes `totp_code`. Devices live in each tenant's `rustango_user_totp` (system app `rustango_tenancy_user_totp`), sealed under `RUSTANGO_SECRET_KEY`; `reset-user-totp` and `tenancy::reset_user_totp` remove one, and `reseal-tenant-secrets` covers them.
- `check --deploy` warns when a tenant provider signs users up but no default role grants `auth.access_admin` and no role map or landing rule sends them elsewhere.
- `ConnectFault::LoginNotAllowed`: the server lets the login in from nowhere here (PostgreSQL `28000`, MySQL `1130`).
- `RunKind::AdoptLogin` and `RunKind::RotateLogin` for login runs; `rotate_password` rows still read as `RotatePassword`.
- Database tenants whose URL names their `rgo_t_` login get its password filled in. Pools, `migrate-tenants`, background pools, decommission, `migrate-tenant-storage` and the console's connection test fall back to `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS`'s on a refused password; a missing login is `LoginError::NotEnsured`, a login other than the recorded one `LoginError::RecordMismatch`. The secret is read only for such tenants.
- `ensure-tenant-roles` covers database tenants on every backend, with `--tenant`, `--check` (read-only; exits non-zero while a tenant is shared or not isolated; logs in as each login and, when it migrates, creates and drops a table), `--adopt` (moves a shared or pre-0.96 tenant to its own derived login without downtime, recreating MySQL views, routines, triggers and events under it and handing Postgres ownership over after the switch), `--rotate` / `--discard-old` (fleet secret rotation) and `--rotate-generation` (one tenant). Adopt and generation runs are recorded (`RunKind::AdoptLogin`, `RunKind::RotateLogin`). A stopped adopt is finished by running it again: objects it dropped are put back first, and after the switch only the hand-over runs. The old login keeps its own `CONNECT` until the hand-over, and MySQL triggers keep their order.
- `User` and `AdminUser` have `joined_at`, set by the framework on insert and never rewritten by `save`; read it with `joined()`, keep it on trusted imports with `with_joined_at`. `Account::joined_at` / `with_joined_at` carry it, and `check --deploy` counts SSO links older than their account.
- `PrivilegeReport::version_gate` names why a server's version refuses tenant databases (PostgreSQL before 15). `testkit::matrix::Needs` skips a live arm, printing why, on a server the framework refuses for it (engine v2 on MariaDB, tenant databases before PostgreSQL 15, no MySQL `SYSTEM_USER`).
- SSO provider rows name the sign-in pages that offer them: `pages` on `SsoProvider` and `SharedSsoProvider` (empty: every page), narrowed per tenant by `SsoSharedOverride.pages`. A page is a `LoginPage`: `TENANT_ADMIN`, `MEMBER`, `ADMIN`, or `LoginPage::new("staff")` for an app's own. Engine v2 ships the columns as three new system apps.
- `tenancy::sso::list_providers` (a tenant's merged providers as `ProviderButton`s, optionally for one page) and `resolve_provider` (one provider with its link key and effective policy).
- `MemberAuthConfig` gains `page`, `shared_providers` (default off), `on_sign_in` (an `OnSignIn` hook that gets the signed-in `SsoSignIn` instead of the member cookie) and `error_url` (`?sso_error=<code>`, `SsoFailure` is public).
- `SsoSignIn::redirect_with_code` and `tenancy::sso_handoff::redeem_app_code`: a signed one-time code for an app's own frontend, in the URL fragment, single use on every replica, bound to the tenant, page and browser; the redeem rechecks the provider and reloads the user.
- `JwtAuth` serves `POST {prefix}/sso/redeem`: it trades that code for a login pair (`Config::sso_page`, default `member`).
- `member_sso_router` serves `{login}/providers`, the page's providers as JSON for an app's own sign-in screen.
- Central SSO callback: a shared provider with `central_callback` on sends every tenant's sign-in through one host (`[tenancy] sso_central_host` / `RUSTANGO_SSO_CENTRAL_HOST`), so the IdP lists one redirect URI. The host hands the browser back to the tenant's `{login}/sso/{slug}/handoff` with a single-use token bound to the tenant, origin, page and browser. No tenant may claim that host, and boot refuses it on the apex or without `Secure` cookies outside dev.

### Changed

- `tenancy::authenticate_user` takes the `TenantSlug` and returns `Authenticated`: a user with a TOTP device comes back as `NeedsCode`, which yields the user only for a right code; its wrong codes count toward the tenant login lock.
- `tenancy::sso` is public and builds with `tenancy` + `sso` (no longer `admin-sso`), so member-only builds get the shared-provider registry table.
- A shared provider offered on member pages links accounts by email only when the tenant has an override row for it.
- The tenant admin login lists nothing when either provider table cannot be read, instead of the other side's rows alone.
- HTTP Basic refuses a tenant user with a confirmed two-factor device: it cannot carry a code. Confirming a device ends the user's other sessions.
- `require_access_admin(bool)` and `admin_require_access_admin(bool)` stay as shortcuts: `true` is `ConsoleAccess::AccessAdmin`, `false` `AnyActiveUser`.
- `create-tenant --server` (and the console, API and webhook equivalents) creates the tenant's derived login through the login service, not a slug login with a random password, and stores its URL without a password.
- Admin connections (`Pool::connect_admin`, so `ServerAdmin` and saved servers) log no statements, slow ones included: login SQL carries passwords.
- While `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` is set, every tenant pool on a derived login (schema roles included) is rebuilt after `org_change_settles_within`, not only one on the previous secret after 30 s.
- Beside a separate migrator, the migrator takes TEMP and `public` CREATE from PUBLIC in the tenant database where it may, before refusing a login that can still create (PostgreSQL 14 and older grant that CREATE to PUBLIC).
- Schema tenants: a role or PUBLIC that can still create objects is refused as `LoginError::CanCreate` with the revokes to run, read and fixed through the login emitter.
- Schema tenant roles are set up through the login service: no single transaction but the role's lock, `USAGE` on the schema granted last so a stopped run leaves nothing usable, the password set only when the role refuses it, and a role holding more than its plan refused with the revokes; every set-up, first pool included, takes back what a role holds on another tenant's schema; set-up runs on the connection holding the lock, so a one-connection registry pool works.
- Login DDL, grants and catalog reads moved off `Dialect` into one backend emitter per server; `ServerAdmin` reads the server's settings once at connect, and MySQL grants spell `_` in a database name as `partial_revokes` reads it.
- PostgreSQL `28000` (pg_hba.conf) is `ConnectFault::LoginNotAllowed`, no longer `AuthFailed`; only a wrong password falls back to the previous role secret.
- Beside a separate migrator, a shared app login hands over only what it owns in the tenant's database, one object at a time; `REASSIGN OWNED` (which takes its other databases too) runs only for the tenant's derived login. The step runs through the login emitter.
- A purge drops a tenant's login through the login service, refusing while it still owns objects elsewhere; a tenant on its derived login has its database dropped by the saved server's admin, and on MySQL every login's grants on the dropped siblings are revoked, so a reclaimed name inherits none.
- A reclaimed interrupted create drops the login its record names, when it names one, not one derived from the database name.
- A debug-build fleet `dbmigrate` needs about 1.25 MiB of stack, down from about 2.3 MiB: the CLI dispatchers and run steps build their futures on the heap.
- A Postgres or MySQL `url_template` with no user logs in as each tenant's derived login (made by `ensure-tenant-roles`), not as the server's default user.
- M2M `set` deletes only the links that go and inserts only new ones, so a kept link keeps its row; the same for `generic_m2m`. `add` and `set` stamp `auto_now*` and `default_uuid_v7` columns of a through model.
- `truncate` empties a `schema = "…"` model's own table instead of refusing it, and a shared schema alias refuses it like any other write; `truncate_cascade` still refuses such a model.
- Engine v1 `makemigrations` indexes each new foreign key that no index, unique column or primary key covers (`<table>_<column>_idx`), as engine v2 does. Existing foreign keys are left as they are.
- `migrate` and `dbmigrate apply` create `rustango_jobs` and `rustango_jobs_failed` (on each tenant under tenancy) when the `jobs-postgres` feature is on, and bring an older job table up to date, so a queue needs no `ensure_table` at boot.
- `dbmigrate make` lists the models it read, by app, and warns on an app with no registered model (the linker drops a model nothing references).
- Migrations v2: `make --fill` on PostgreSQL and MySQL keeps the value as the new NOT NULL column's default until the contract file drops it, so code deployed before the change keeps inserting. A value that cannot be a default on every backend is refused (use `--no-split` for the one-step fill). A fill on a nullable or defaulted column stays one file: the fill is a temporary default, ended in the same file. `status` shows a pending contract file's expand age, `check --drift` notes the temporary default, and MySQL drops or sets a literal default without rebuilding the table.
- Migrations v2 refuses PostgreSQL before 11 and MySQL before 8.0.16 (MySQL's floor was documented but not checked).
- Migrations v2: ledger rows of a linked library or a framework app with no files in this build warn instead of blocking a run.
- Migrations v2 `make` maps a JSON default `'{}'::jsonb` / `'[]'::jsonb` to `portable_default` when one raw string cannot serve every configured backend.
- A project with no migration file yet that declares `[migrate] engine = "v2"` in its `config/` is an engine v2 project to every engine check, also before the CLI loads settings (`server::Builder::migrate`, `startapp`, menus).
- The admin stylesheet is a file, `<static_url>/theme.css`, with its fonts under `<static_url>/fonts/`, served by the bare and the tenant admin.
- Every admin page has `<meta name="viewport">`, so phones get the mobile layout.
- The 403 and table-not-migrated admin pages share the new layout instead of unstyled HTML.
- Past the count cap a list shows "10,000+ rows", a pager without a last page, and facets without counts (bools and choices from the schema, FK values from the target table); no GROUP BY runs over the big table.
- `JobQueue` is split into `JobRegistry` (`register`, `register_with`) and `JobSink` (`dispatch`, `enqueue`, `dispatch_at`, `cancel`); `JobQueue` keeps `start`, `shutdown` and `pending_count`. The email and webhook job helpers take the narrower trait.
- `register_with` closures receive the run's `JobCtx`: `|job: T, ctx: JobCtx|`.

### Removed

- `rotate-tenant-password`, `server_tenant::rotate_tenant_password` / `rotate_password_recorded` / `rotate_password_in_run`, `TenantProvisioner::rotate_password_in_run` and the console's "Rotate database password" button: tenant passwords are derived now; `ensure-tenant-roles --adopt` moves a tenant onto its derived login and `--rotate-generation` rotates it.

### Fixed

- m2m `set` on MySQL no longer fails with a duplicate key when a concurrent `add` commits the same link: its re-check is a locking read.
- A job queued inside a block on another pool wakes its worker after its own pool's block commits.
- `Builder::ledger` refuses a name only for engine v1's own tables; engine v2's longer table names are checked when its ledger is created.
- A project whose migration files decide the engine no longer reads `config/` for it, so a config that does not load fails only a project with no files.
- Adopt and a generation bump store a derived login's URL without its password, so a secret rotation no longer strands the tenant; `ensure-tenant-roles` and `--adopt` strip a password an earlier run stored.
- A `--server` create and its dry run derive the login from `TenantPools::login_secrets`, not only the environment.
- `ensure-tenant-roles` and `--adopt` refuse when another tenant cannot be read (its grants could not be taken back), and read every tenant once per run.
- The tenant admin sidebar links "Pending sign-ups" for signed-in users who may decide them.
- `migrate-tenant-storage --dry-run` checks the source login again, without connecting.
- `JwtAuth`'s `POST /sso/redeem` asks an enrolled user for `totp_code` (`RedeemInput` has the field), through the tenant login's code lock; a missing or wrong code leaves the app code unspent.
- The central SSO host's start clears older flow cookies and is refused while the client's SSO limit is spent.
- An SSO user refused console access at the code step, or after a central sign-in, gets the same SSO refusal audit and notice as at the callback.
- The SSO stale-link check reads `joined_at`, not the app-set `created_at`: editing or importing `created_at` no longer drops a user's links. `loaddata` of a dump without `joined_at` copies `created_at`, as the upgrade does on both engines.
- One permission-fault classifier (PostgreSQL 42501, MySQL 1044/1142/1143/1227/1410, SQLite PERM/READONLY/AUTH) serves tenant jobs, server admin, connect diagnosis and temp tables. A MySQL tenant login with no rights on the job tables is now `denied`, not `not_migrated` forever, and the log names the fix that fits (`ensure-tenant-roles` only for PostgreSQL schema roles).
- A default-only `alter_column` to an expression default such as `CURRENT_TIMESTAMP(6)` applies on MySQL (it failed with a syntax error); only a literal default uses `ALTER COLUMN … SET DEFAULT`, so PostgreSQL, MySQL and SQLite end in the same state.
- A `min`/`max` validation error reads as words ("value 3000 is not between 1450 and 2100") instead of showing `Some(..)`.
- The admin home and list Add links follow the add permission and `add` hook, not the change permission.
- A list past the count cap no longer fails on Postgres when its active FK facet value is past the shown ones.
- A model on an auto-created m2m junction's table: engine v2 `make` wrote the bare junction in its place (inserts then failed on the missing columns) and engine v1 created the table twice. Both refuse it now and name the fix.
- Engine v1 no longer drops a junction with its rows when it becomes a model's table (or back); it refuses the change.
- Migrations v2: `make --rebase --app <app>` of a database-alias app checks that alias's ledger, and only rows of the file's own app.
- Migrations v2: drift checks compare PostgreSQL `timestamp(N)` / `time(N)` with or without time zone correctly, and see a case-only change to MySQL enum values.
- Migrations v2: the MySQL catalog reader no longer reads a view as a table. It and `inspectdb` count MariaDB system-versioned tables as tables.
- An audited `schema = "…"` model's `truncate` / `truncate_cascade` emptied the same-named table in the connection's own database.
- Engine v1 records a rollback that fails part way and refuses to run it again (`MigrateError::RollbackUnfinished`); a failure inside a non-atomic migration's first operation is recorded too.
- `manage migrate` returns `PartiallyApplied` / `Unfinished` typed after the system chain or another app folder applied, not as text.
- Engine v2 `adopt` refuses a database with an engine v1 migration or rollback recorded as unfinished.
- A ledger name whose marker or engine v2 tables would pass 63 bytes is refused instead of failing on MySQL and colliding on Postgres.
- Creating a tenant refuses a sibling name that is an existing off-pattern tenant's database; its first run would have adopted it.
- Boot-time `ensure_table` helpers (job queue, content types, audit, TOTP, passkeys and the rest) look up their indexes first and create only the missing ones, so a boot no longer queues behind an open write on PostgreSQL.
- A fleet migrate no longer looks up the URL of each database tenant whose schema-alias names are all claimed.
- Nine CSS variables the templates used were never defined (the login button text was black on the brand colour).
- Required fields are no longer red before the user types.
- `[brand] primary_color` on the error pages no longer needs the `tenancy` feature.
- A PostgreSQL tenant purge refuses new connections to the database before it ends the tenant's sessions, so another pod reconnecting no longer makes the drop fail half-way.
- Schema tenant roles can use tables a second login makes (the app beside a `[migrate]` login, as `ddl_pool` does), in the tenant schema and its sibling schemas, and role set-up and sibling grants no longer fail on a table another login owns. Ledgers stay read-only to the tenant role whichever login creates them.
- `TenantDbError::Busy` and `TenantDbError::LeftClosed` (new): a drop whose own sessions kept the database busy, and one that could not let new sessions in again after failing.
- `with_tenant` and `for_each_tenant` use the tenant's cached pool, or a small pool of their own closed after the step, so a sweep over more tenants than the cache holds no longer evicts busy tenants' request pools.
- A MySQL job claim runs at READ COMMITTED, so workers polling a busy queue no longer hold up dispatch inserts with gap locks.
- A job's stored schema-alias names no longer override those of the tenant it runs on; a queue stores the target pool's names.
- Outside the server, `with_tenant`, `for_each_tenant` and tenant job workers ran on a tenant parked by a failed migration; they refuse it now in any binary.

## [0.95.0] — 2026-12-12

The last release that breaks the API before 1.0.0; see UPGRADING.md. Thanks to [Aleksandr Pastukhanov](https://github.com/apastukhanov), who led migrations engine v2. **Upgrade step:** roles now have a `managed` flag, false on existing rows. Seeds and SSO role maps refuse an unmanaged role, so after `migrate` adopt each role they name with `manage adopt-role <tenant> <name>` (or tick Managed as a superuser).

### Added

- `require_any_perm(&[..])` and `require_all_perm(&[..])` route layers, and `PermRule::any` / `PermRule::all` for `permission_required` and `permission_required_or_403`.
- `CallerPerms`: a handler extractor for the caller's codenames (the auth layer's user, else the tenant session's), read once per request and shared with the permission gates.
- EdDSA (Ed25519) keys in `jwt-asym` and `OKP` keys in `Jwks`; the key still picks the algorithm.
- `CacheJtiStore`: spent JWT ids in a shared cache such as Redis, one atomic `add` each, global (`~jti:<id>`, out of reach of app keys) or per tenant through `CacheJtiStore::in_scope`. A process-local cache is refused with `UnfitJtiCache`.
- `RedisCache::get_many` is one `MGET` instead of a `GET` per key.
- `docs/deploying-kubernetes.md` (also de, es, fr): Job, initContainer or boot migrate, probes, expand/contract order, exit codes for a Job's `podFailurePolicy`, PgBouncer, keepalive, fleet rollouts and read-only images.
- `migrate_v2_k8s_tri`: real `runserver` and `dbmigrate` processes on PostgreSQL, MySQL and SQLite, killed or stopped mid-batch, in wait mode and over a 20-tenant fleet. The test-only `_failpoints` feature adds its pause point.
- `openapi_router` (`/openapi.json`, `/docs`, `/redoc`) now needs only the `openapi` feature, so hand-written routes get docs without `admin`.
- `docs/roadmap.md` (also de, es, fr): the road to 1.0 with target dates, a done / partial / planned / not planned table for every feature area, and parity tables against Django, Laravel and Cot.
- `Cli::request_id` / `server::Builder::request_id` set the framework-mounted `RequestIdLayer` (e.g. `always_generate()`). An inner `always_generate` layer also replaces an id taken from a trusted proxy's header.
- `[migrate] table_lock_timeout_secs` and the `--table-lock-timeout <secs>` flag (5 s by default): how long a migration statement waits for a table or row lock, in both engines. `with_table_lock_timeout` sets it for an embedded run and `TableLockTimeout::install` for the process; running out is a typed `MigrateError::TableLocked` naming the table.
- `OwnedBy::subject(kind, column)` scopes ViewSet rows to the request's `ActingSubject` (a customer, a person) instead of the user, on every action and with the create pin. Only an app `SubjectResolver` mounted with `RouterAuthExt::resolve_subject` sets it; no subject fails closed.
- `ViewSet::select_related` / `prefetch_related` / `prefetch_related_filtered` fill a serializer's `nested`, `slug` and `many` fields in a fixed number of queries per page; related rows stay inside their model's soft-delete and queryset scopes.
- Serializers render for the caller: `SerializerContext`, `from_model_in` / `to_value_in`, `#[serializer(requires_perm = "…")]` to hide a field without the codename (a ViewSet write sending it is a 403), and `#[serializer(method = "…", context)]`. A ViewSet renders an unloaded `nested(strict)` field as `null` instead of panicking.
- `ViewSetPerms::with_list_any(…)` … `with_destroy_any(…)`: an action can require one of several codenames, on top of its all-of list.
- `auth::jwt::Validation` with `decode_with` / `decode_at_with`: opt-in `iss`, `aud` and clock-skew leeway checks; a mismatch is `JwtError::InvalidIssuer` / `InvalidAudience`. `decode` is unchanged.
- RS256 / ES256 JWTs: `jwt-asym` adds `PublicKey` / `PrivateKey` (PEM), `encode_with_key` and `decode_with_key`; `jwt-jwks` adds `Jwks`, a cached JWKS URL verifier shared with SSO id_tokens. Each verifier accepts only its own algorithms, so `alg: none` and HS256 keyed with a public key are refused. HS256 stays the default. `cargo rustango new --features` offers both.
- `raw_execute_on` / `raw_query_on` run raw SQL on any executor: a held `PoolConn` (advisory locks around DDL, session variables, temp tables), a `PoolTx` or a `Pool`.
- A failed bind (`runserver` and every serve path) names the address and how to change it: `--bind`, `RUSTANGO_BIND` or `[server] bind` under `run-server`, the `serve(addr)` argument otherwise.
- `sql::tenant_schema_strict` / `tenant_databases` (and `_on`) for schema or database names read from data: only a schema-alias key or the tenant's own databases pass, anything else is a typed `SchemaAliasError::NotOwn`. `SchemaSource::own_name()` names the source's tenant.
- `sql::compile_with_names` and `with_schema_names` run a compile or a task with a tenant's `SchemaNames`, `CurrentTask` is the task's own `SchemaSource`, and `SchemaSource::own_name` gives a tenant's own database name; the schema-alias guide names them.
- `auth::ApiKeyId`: `require_auth` (a stored key) and `HmacAuthLayer` (the signed `keyId`) leave it in the request extensions for audit lines and per-key limits. It is never the secret.
- Rate limits keyed by the signed-in user, the API key's id, a user per route (`KeyBy::User` / `ApiKey` / `UserRoute`) or your own closure (`KeyBy::custom`), plus an `on_limited` hook to shape the 429 body, on both limiters. Both fall back to the client IP when no user or key is present.
- Azure storage with Microsoft Entra ID, no account key: `AzureConfig::entra(account, AzureIdentity::managed_identity() / workload_identity_from_env() / ClientSecret {..}, container)` uses bearer tokens for blob calls and user delegation SAS for `presigned_get_url` / `presigned_put_url`. Tokens and keys are cached; a 401 retries once with a fresh token. Account-key setups are unchanged.
- Strict ORM ordering: `Post::views.desc()` / `.asc()`, with `.nulls_first()` / `.nulls_last()`, in `order_by` / `reorder`, `aggregate().order_by` and a window's `order_by` (no NULL placement there).
- Strict ORM expressions: `Post::views.f()` (a `ModelExpr<Post>`) and bare columns in `set_expr`, `eq_expr` and the other `*_expr`, and `order_by_expr`; arithmetic or a compare with another model's column does not compile.
- Strict ORM relations and aggregates: `select_related(Post::author)` and `fetch_with_prefetch(qs, Post::author, ..)` take only a `ForeignKey` column; `sum` / `count` / `avg` / `min` / `max`, the window functions, `partition_by`, `group_by` and the queryset `sum::<U>(col, ..)` take typed columns. The string forms stay.
- `docs/orm.md` (and de / fr / es) names the strict and relaxed ORM flavours, with a table, documents `set_typed` / `Column::set` / `Column::set_expr`, and shows strict examples first; `docs/stability.md` covers both.
- `auth::session_store::SessionOwner`: who a session belongs to, a `UserId` or an app key such as `"op:1"`. `core::AgentId` and `JwtClaims::agent_id_in`, the typed exit for agent tokens. `jwt_lifecycle::TokenType` and `ClaimsError`.
- `ViewSet::without(WriteAction)` leaves one write action (create, update or destroy) out of the router and the OpenAPI document; the dropped verb answers 405.
- `docs/stability.md`: the 1.0 stability promise — what semver covers, what is exempt, trait defaults, the axum/sqlx/Tera major rule and the MSRV policy.
- `DbJtiStore::with_spent_cache(capacity)` keeps ids read as spent in memory until their row may be pruned, so a revoked token presented again costs no query; a live answer is never cached. A `jti_store` bench measures the per-request check.
- `JwtLifecycle::issue_pair_for_tenant` / `issue_access_for_tenant` mint tokens bound to a tenant's slug and org id, now that apps cannot set those claims.
- `JwtLifecycle::issue_pair_for_user` / `issue_pair_for_tenant_user` stamp `iat` after the user's last logout-all, so `JwtBackend` accepts a pair minted in that second.
- Constructors for the structs that became `#[non_exhaustive]`: `Operator::new`, `OrgHost::new`, `TenantDatabase::new`, `UsedJti::new`, `SharedSsoProvider::new`, `SchemaSnapshot::new`, `IndexSnapshot::new`, `Join::inner` / `left` / `new`, `WindowFrame::rows` / `range` / `new`, `PageInfo::new`, `NormalizedUser::new`, `TokenResponse::new`, the OpenAPI `Info` / `Server` / `Tag` / `License` / `MediaType` / `Header` constructors, and the other query IR structs' `new`.
- `migrate::Builder::fake_initial(bool)` and `Builder::migrate_with_progress`, so the builder covers every v1 runner permutation.
- Engine v1: `migrate --fake <name> [--system]` on a single database, `--accept-data-loss` on `downgrade` and `migrate <target>`, and `Builder::accept_data_loss` / `Builder::downgrade_plan`.
- `SessionSecret::try_from(bytes)` refuses a key under 32 bytes without panicking; `auth::passwords::generate(length)` makes a random password.
- `auth::User::new(username, password_hash)` and `admin::AdminUser::new(username, password_hash)`.
- `MigrateError::V2 { code, .. }` with a public `migrate::v2::Code`, and `MigrateError::Stopped`, so a caller can branch on an MV2 code or a resumable stop.
- `JtiStoreError`: `JtiStore` methods return `Result`, so a store outage refuses tokens by type.
- `TenancyError::{SchemaModeUnsupported, MissingDatabaseUrl, BackendMismatch, BadOrgRow}` and `SqlError::FeatureNotSupportedInDialect`.
- Constructors for `TenantContext`, `WebhookState`, `PendingEntry`, `ConflictClause::do_update` and the agent models.
- `core::tenant::StoredValueCheck`, the result of `Org::check_stored_values`, can now be named.
- `#[rustango(schema = "…")]` puts a model on a table in another database (MySQL) or schema (Postgres). `[tenancy.schema_aliases]` makes it a logical name each tenant resolves (`pattern`, `no_tenant`, `map`; a map entry with no capture is a shared name, for unmanaged models only). `sql::tenant_schema` / `tenant_schema_on` give the physical name for raw SQL, refusals are a typed `SchemaAliasError`, and `migrate::downgrade_plan` prints a rollback without running it. The rule matches whole names, every template uses every capture, it is installed once per process, and one table name takes one schema. Changing the rule for existing tenants is not supported.
- Registry table `rustango_tenant_siblings` records which tenant owns each database (Postgres: schema) the rule names, one owner per name and server by unique index; sibling names are lowercase. Each tenant run claims its names, creates its siblings and grants them (the tenant login's `user@'%'` on MySQL, shared siblings read-only), and a run whose names differ from the claimed ones is refused. `TenancyError::SiblingRights` refuses a login that cannot migrate a sibling (rights read as unknown under MySQL `partial_revokes`).
- `create-tenant` refuses a tenant whose own or sibling name is shared, the registry's, claimed by another tenant, or (schema mode) another tenant's schema, before anything is made. A MySQL tenant made on a saved server gets its siblings at create (an existing one is refused). `purge-tenant` drops only the siblings the tenant claimed, never a shared one, keeps the Postgres guards, and removes the claims with the tenant row.
- Engine v2 places tables: `schema` on `create_table` and a new `move_table` op, stamped with the lowest `format` / op `v` they need; `--plan` prints `-- places: <logical> = <physical>`, resume probes where each unit wrote, and `dbmigrate adopt` keeps a table's `schema`. `MV2-E035` refuses a placed file on SQLite or in an `every_database` file, `MV2-E036` a model the rule cannot serve, `MV2-E037` a `create_table` or `move_table` whose names the target schema already holds (a MySQL move of a table with triggers too), before any statement.
- Engine v1 runs placed tables too: reconcile reads a placed table where it lives, and `makemigrations` refuses a changed `schema` with `MigrateError::MovedTable`, which points at engine v2. A run with no per-tenant names for a placed table (a tenant with no rule, or `no_tenant = "logical"`) is refused before any DDL.
- Every built-in password login (tenant, tenant admin, operator console, admin, JWT and HTTP Basic) verifies through one `PasswordHasherChain`. Install one with `Cli::password_hashers(chain)` or `auth::password_hashers::configure_password_hashers`, and users with an older hash (bcrypt, …) sign in and get an argon2id hash. The default stays argon2id alone. `auth::passwords::verify_login` runs the chain for an app's own login.
- The operator console's sign-in page says it is the operator console and that site users sign in at their site's own address (`your-site.<apex>`).
- `cache::configure_shared(cache)` installs the app's shared cache, and the `Cli` connects `[cache] backend = "redis"` at `runserver`. Account lockout, the login limits, `RateLimitLayer` and the HMAC nonce store count in it unless given their own cache.
- `cache::OnStoreError::{Allow, Deny}` and `.on_store_error(..)` on `RateLimitLayer`, `CacheRateLimitLayer`, `LoginThrottle`, `HmacAuthLayer` and `IdempotencyLayer`: `Deny` refuses while the cache fails (`429` from a limiter, `503` otherwise); `Allow` stays the default.
- Boot logs one warning for each security store that counts per process or stores nothing; `cache::warn_weak_stores()` does the same for an app served another way.
- `[migrate] boot = "migrate" | "wait" | "off"` and `Cli::migrate_on_boot(MigrateOnBoot::Wait)`: in wait mode an engine v2 server never migrates and keeps `/ready` at 503 until the database, or the registry and every tenant, reaches its head, for a Job or initContainer that migrates.
- `[migrate] engine = "v1" | "v2"`: boot refuses a missing migrations dir or files of the other engine.
- `MigrateExit` and `manage::exit_code`: `dbmigrate apply`, `down` and the fleet exit 0 done, 65 refused, 69 lock lost or timed out, 75 stopped and resumable, 1 otherwise. New `MigrateError` variants `LockLost`, `HungLockHolder`, `MigrationsDirMissing` and `TenantsFailed`.

### Changed

- `cargo rustango new` closes with links to both repositories, the framework and Rustango CMS, and asks for a star on each; the generated README names the CMS too.
- `PgJobQueue` reclaims stuck rows by default: a started queue unlocks its own rows (its `queue_name`, or unnamed rows) locked longer than 5 minutes (at least three heartbeats), so a killed worker's jobs run again. `.no_reclaim()` turns it off.
- `auth::permissions::assign_role_tx` and `remove_role_tx` return `TenancyError` instead of `ExecError`, like the other permission functions.
- `SsoProvider` and `SsoSharedOverride` are `#[non_exhaustive]`: build them with `SsoProvider::new(slug, kind, client_id, client_secret)` and `SsoSharedOverride::new(shared_slug)`.
- A `#[rustango(soft_delete)]` model hides soft-deleted rows from every queryset by default (an implicit `"soft_delete"` global scope); `.with_trashed()` lifts it. Lookups from a held row still see them.
- `get_or_create`, `first_or_create`, `update_or_create`, their `_tx` forms and `find_or_insert` refuse with `ExecError::SoftDeleted` when only a soft-deleted row matches, instead of adding a duplicate, overwriting the row, or failing on a key conflict, also when the soft-deleted row lands between the check and the insert. `find_or_insert` now runs through `get_or_create`; its errors name `find_or_insert`.
- The `RuleChanged` schema-alias refusal points at the "Changing the rule" docs section.
- A request reads the caller's codenames once for all its permission checks (ViewSet gates and read-back, cascade checks, template views, `require_perm`, `permission_required`); `has_perm`, `has_any_perm`, `has_all_perms` and `user_permissions` share that one-query read. Codenames compare exactly on every backend, MySQL included.
- One identity type per job: `AuthUser` is gone and `AuthBackend` returns `AuthenticatedUser`. `Principal` and `AuthenticatedUser` have private fields, accessors and builders (`Principal::user(id).superuser(true).tenant(t)`); a principal's tenant is a `TenantSlug` and `PrincipalKind::Agent` carries the `AgentId`.
- `UserId` lives in `rustango::core`, re-exported from `auth`, so `sessions` names a user without `tenancy`. The JWT issue methods, `JwtClaims::user_id_in`, `Principal::may_access`, `McpAgent` and `issue_agent_token` take or return typed ids; `JwtClaims.typ` is a `TokenType`.
- `SessionStore::{login, sessions_of, revoke, revoke_all}` take `impl Into<SessionOwner>` and `Session::user()` returns one; the stored format is unchanged.
- The `auth::decorators` gates admit a user an auth layer proved (Basic, Bearer, a custom backend) as well as the session cookie's, and a session user reaches the handler as its `Principal`. A credential bound to another tenant or to none, and an agent token, get 403; admin sessions and impersonation cookies never pass. ViewSet superuser-only fields and ownerless media uploads need a superuser of the routed tenant.
- An impersonation names no user: `AdminSession.user_id` is `None` while an operator impersonates, and `TenantSessionPayload::user_id()` is `None` for one (`uid` and `imp` are private).
- New `regex` dependency, pulled in by `tenancy`.
- Schema aliases take the tenant from the connection: `TenantPools` tags each tenant pool it builds (schema and database mode), a `&mut TenantConn` names its tenant on every backend, and a request names only the tenant it was dispatched to. A tenant the pattern does not match is refused, and so is a pool opened by hand on a tenant's database or schema; a bare connection outside any tenant scope refuses an aliased table.
- `testkit::matrix::Backend::admin_url` panics, as `pool()` does, when `RUSTANGO_REQUIRE_LIVE` names its backend and the URL is unset.
- The Postgres `SqlExecutor` impls are `&PgPool`, `&mut PgConnection` and `&mut PgListener`, not every sqlx executor; a `&PgPool` names its tenant's schemas.
- `tenancy::create_api_key` takes a typed `UserId` instead of a raw `i64`.
- The operator console is built with one builder, `OperatorConsole::new(pools, secret)` plus `.read_only()`, `.provisioner(p)`, `.impersonation(..)` and `.brand_storage(s)`; the registry comes from the pools.
- `TenantPools` has one accessor per need, each refusing a tenant in maintenance: `registry()`, `scoped_pool(org)` (now a `sql::Pool` on every backend), `acquire(org)` and `ddl_pool(org)`. `acquire` used to skip the maintenance check.
- `TenantPools::url_template` and a backend check on database-mode tenants: an org whose `backend_kind` is not the pools' backend is refused with `BackendMismatch`.
- `tenancy::migrate_tenants(&pools, dir, MigrateOptions)` migrates the registry and every tenant with either engine and returns one `TenantMigrationReport` (now with `registry`); the engine v1 runners are `#[doc(hidden)]`, the old Postgres one renamed `migrate_tenants_pg`.
- `TenantPools::with_registry` keeps the registry on any backend (a Postgres registry with SQLite tenants), and `&mut TenantConn` runs the ORM's `_on` calls on MySQL and SQLite.
- The mounted tenant lookup is a trait impl, not a registered hook: a build without it does not compile, so a request under a tenant can never read as global.
- Before the 1.0 freeze, more public structs and every struct variant of the error and migration-event enums are `#[non_exhaustive]`; the M2M managers' fields are private. UPGRADING lists each type and its constructor.
- Engine v1 internals, the per-ledger migrate functions, the internal `Dialect` methods and the derive plumbing in `rustango::sql` are `#[doc(hidden)]`, outside the semver promise. `auth::passkey::verify` is hidden too. `TenantPoolInvalidator` and `TenantProvisioner` are sealed; `OrgGeneration` is crate-private.
- `PoolError::Connect` carries the `ConnectDiagnosis`; the permission API passes `ExecError` through instead of a text-only driver error. The duplicate `SqlError` variants are merged and the dead one removed.
- The tenancy context and agent types, `PendingEntry`, `ProvisionPayload` and the `QueryError` / `ConflictClause::DoUpdate` struct variants are `#[non_exhaustive]`.
- Docs name `ExecError::is_not_found()` as the stable "no row" check.
- Building the admin panics, naming each model and column, when `fieldsets` leave out a NOT NULL column with no default on a table it can add to; that create form could never save. It was a boot warning.
- Every DB call in `rustango::sql` takes the pool, transaction or executor last, and `save_if` / `save_if_on` too; `save_if` returns `SaveIf::Saved` or `SaveIf::Stale` instead of a row count.
- `_pool` names with no bare sibling are gone: `bulk_upsert`, `bulk_insert_or_ignore`, `fetch_with_prefetch`, `UpdateBuilder::execute`, `ForeignKey::get`, `check_unique_together` (now on any reusable executor), and in `orm::audit` / `orm::fixtures` `ensure_table`, `fetch_for_entity`, `cleanup_older_than`, `cleanup_keep_last_n`, `load_into`, `load_all`.
- More `_pool` names with no bare sibling are gone, outside the ORM: the permission, agent and key functions, the migrate runner, `i18n::db`, `PgJobQueue`, `tenancy::{authenticate_user, authenticate_operator, ensure_api_keys_table}`, `forms::PreparedSave::commit` and `BackendKind::of`. `PgJobQueue` lost its Postgres-typed twins: the one name takes any pool. UPGRADING has the table.
- `QuerySet::explain_on(options, executor)` takes the executor last; `fetch_with_prefetch_related_on` is the executor form of `fetch_with_prefetch_related`.
- One name per `QuerySet` behaviour: `lock_for_update`, `in_random_order`, `take`, `skip` and `replace_order_by` are gone (use `select_for_update`, `order_random`, `limit`, `offset`, `reorder`). `docs/stability.md` lists the pairs that stay on purpose.
- `VersionStrategy::or_default(version)` gives `ApiVersion` a version when the request sends none; a `Query` version is percent-decoded.
- `JwtBackend::new` and `JwtLifecycle::new` take a `SessionSecret`, so a short key cannot reach them; `member_auth::mint_cookie` returns `Err(UnsavedRow)` instead of panicking, and a short JWT key is `JwtError::WeakKey`.
- Passkey `verify_registration` / `verify_authentication` take the user-verification policy, `Required` by default, and the options ask for `required` too; a touch-only key needs `UserVerification::Preferred`.
- TOTP: `TotpSecret`'s bytes are private (`TryFrom<Vec<u8>>` enforces `MIN_SECRET_BYTES`), and the functions take a `TotpConfig`, which `otpauth_url` writes into the URL.
- `api_keys::generate_key` returns a `NewApiKey { token, prefix, hash }` with a redacted `Debug`; `ApiVersion::as_str()` is `None` when no version was sent; the redirecting decorators take a `LoginRequiredConfig` or a login URL; `tenancy::password` is crate-private.
- `User` and `AdminUser` have their `email` column in every build and are `#[non_exhaustive]`, so a dependency turning on `sso` or `admin-sso` no longer changes their fields or the schema. `create-user --email` works without `sso`.

- `ForeignKey<T, K, On>` is a struct with private fields: `new`, `key`, `into_key`, `is_loaded`, `value`, `into_value`, `get`, `get_on` and `from_parent`. The `Unloaded` / `Loaded` variants, `unloaded`, `loaded`, `pk` and `pk_ref` are gone.
- `ForeignKey` equality and hashing compare the key only, loaded or not.
- A FK to a non-PK column names it in the type, `ForeignKey<Country, String, rustango::col!(Country::code)>`; `on = "…"` on a `ForeignKey` field is a compile error. A key type other than the target column's fails at the model.
- `col!` names only a `primary_key` or `unique` field, and `FkTarget` is sealed. `from_parent` returns `UnsavedRow`, which now names the column it missed.
- `ForeignKey::get` no longer scans the registry to guess the target column, so two FKs to one model on different columns both load. `ExecError::AmbiguousForeignKeyTarget` is gone.

- The model shortcuts (`find`, `all`, `count`, `refresh_from_db`, `bulk_insert`, `upsert` …) moved to the prelude traits `ModelShortcuts`, `PkShortcuts` and `SoftDeleteShortcuts`; a field or user method with a shortcut's name now compiles. Only the write core (`objects`, `insert`, `save`, `save_if`, `delete` and their `_on` / `_tx` forms) stays inherent, frozen for 1.x; a field with one of those names is a compile error.
- The generic FK accessor is `{name}(&pool)`, not `{name}_pool(&pool)`. `bulk_insert` and `insert_or_ignore` take `&mut` on every model.

### Removed

- The model-level `where_*` shortcuts, `query()` (use `objects()`) and the model-level `sum` / `avg` / `min` / `max` (use the `QuerySet`'s).
- The old paths kept since the 0.80.0 module regroup: the root aliases (`rustango::cors`, `rustango::jwt`, ...), `tenancy::{Org, TenantSlug, User, Principal, ...}`, `tenancy::{permissions, principal, request_tenant}`, `admin::object_permissions`, `migrate::manage`, `auth::oauth2::ClientConfig` and `TenantPool::pool()`. UPGRADING lists each new path.
- The duplicate database-mode stack: `DatabasePools`, `DatabaseTenant`, `DatabaseTenantContext`, `DatabaseTenantRejection`, `DatabasePool` and `DatabaseConn`. `TenantPools` with `url_template` and `TenantContext` do the same.
- The six `operator_console::router*` constructors, the PG-only `TenantPools::{scoped_pool, pool_for_org}` returning `PgPool` / `TenantPool`, `database_pool_for_org`, `database_acquire`, `registry_inner`, `scoped_pool_dyn`, and `TenantPool` / `NoSchemaPool` / `TenantDb::SchemaPool`.
- `DefaultTenantDb` and the default `DB` parameter on `Tenant`, `TenantContext`, `TenantPools`, `TenantConn`, `TenantAdminBuilder` and `Builder`: name the backend or take `TenantScope`.

### Fixed

- Boot `[migrate] boot = "wait"` also waits for each configured database a `database` file targets, so a pod no longer opens while an alias is behind.
- A failed data step (its error, or a retryable one past its retries) exits 1 as `MigrateError::DataStep`, not 65: a Job may retry it. Its ledger error class is `step`.
- The `migration_v2_lab` example reads `config/` and exits with the migrate exit codes.
- Engine v1 no longer runs a partly applied `"atomic": false` migration again from its first operation, re-creates a dropped table or column empty on rollback without `--accept-data-loss`, or records a squash or fake-initial migration over tables whose columns differ from its snapshot.
- Engine v2 boot no longer falls back to engine v1 when the migrations dir is missing on a v2 database; it refuses, and `Builder::migrate` creates no directory, so a read-only image boots.
- A fleet run killed mid-way no longer blocks every later boot: a run of another plan takes over its record once its heartbeat stayed stale past `[migrate] boot_stale_after_secs`; a live one still refuses.
- `dbmigrate down` stops on SIGTERM after the unit in flight and records `stopped`, and a rollback refreshes its heartbeat. `apply --max-duration` with work left exits 75, not 0.
- Engine v2 schema units set no statement timeout (PG `statement_timeout`, MySQL `max_execution_time`), so a role or database default cannot kill a long DDL or index build.
- `Egress::check` bounds its own DNS lookup, so OAuth2, SSO, webhook and S3 callers no longer wait on a stuck resolver; expiry is `TargetError::Dns("lookup timed out")`.
- Migrations v2 on PostgreSQL: a long transactional unit no longer stamps the heartbeat with its transaction's start, which made the holder look hung to booting replicas. `F::Now` on PostgreSQL is now the statement's time (`statement_timestamp()`), as on MySQL and SQLite.
- The migrate lock's session check gives up after 10 s and stops the run as a lost lock, instead of waiting on a silent connection for hours. On PostgreSQL it checks `pg_locks` for the lock's own backend, and the server drops a silent lock session after about a minute.
- `[migrate] database_url` (also `RUSTANGO__MIGRATE__DATABASE_URL`): boot migrate, wait mode and the migrate verbs connect through it, so the app's URL can go through a transaction-mode pooler. Under tenancy it covers the registry and schema-mode tenants.
- MySQL: the migrate lock's session idles out after 60 s instead of a year, so a client that went silent frees the lock about a minute later. Its 2 s check keeps a live run's session busy.
- The migrate lock refuses a transaction-mode pooler such as PgBouncer (`MigrateError::TransactionPooler`), where its session lock leaked to other clients and two runs could both take it. On PostgreSQL a resumed run ends a recorded DDL session only while that backend still runs the unit's statement.
- Schema-mode tenancy refuses a `tenant` migration's `create_extension` (in `migrate` and tenant provisioning) unless the extension is already in `extensions`, instead of installing it in the first tenant's schema where the other tenants cannot see it.
- A second `RequestIdLayer` (the framework mounts one) no longer overwrites the response `X-Request-Id` with a different id: one id per request, the same in the handler, the log span and the header.
- `scheduler::Handle::shutdown` now waits for aborted jobs (up to `Scheduler::shutdown_grace`, 10s by default) and the release of their `once_per_period` locks. Before, a process exiting right after shutdown left the window held for twice the period, so a rolling deploy skipped a run on every pod. A hard kill still keeps the window until its TTL ends.
- The database job queue keeps dead jobs: a job out of attempts or failed fatally moves to `rustango_jobs_failed` before its dead-letter callback runs, so a panicking or missing callback no longer deletes it. `PgJobQueue::purge_failed_jobs` deletes old rows. A queue without either table fails with the new `JobError::TableMissing`; a failed queue read is `JobError::Store`.
- The database job queue's first dispatch inside an `atomic` block reads the table's columns on the block's connection, so a small pool no longer stalls and the job keeps its enqueuer's context. A failed read is an error instead of a job queued without context.
- Migrations v2 `squash` keeps `create_extension` and stateless `raw_sql` ops (triggers, functions, views) in the checkpoint: a fresh install creates the extensions before the tables, then runs the SQL; a range that renames, drops or adds an expression after such SQL is refused. Tenancy setup also sees a checkpoint's extensions, and `check --drift` reports a missing one on Postgres, or one outside `extensions` on the registry.
- Migrations v2 `make` writes an `every_database` `create_extension citext` file when a case-insensitive column first needs it, so a fresh Postgres install no longer fails on `CITEXT`.
- Migrations no longer wait forever behind another session's open transaction: every unit of both engines now runs with the lock timeout, PostgreSQL transactional DDL and engine v1 included; before, only data steps and engine v2 autocommit units had one.
- `makemigrations`, `dbmigrate make` and both `check`s refuse two models declaring one index, CHECK or EXCLUDE name with different definitions (`MigrateError::NameClash`); the snapshot used to keep one and only log a warning.
- `tenancy_manage_mysql_live` runs in its own registry and tenant databases, so it no longer collides with `tenancy_manage_tri` on one MySQL server.
- A `QuerySet` `IN` / `NOT IN` list bound one key per bind drops exact duplicates and, past the bind cap, returns `ExecError::InListUnsplittable` instead of a driver error. `in_bulk_on` drops them before it checks the cap, as `in_bulk` does.
- `aead` no longer calls generic-array's deprecated `from_slice`, so `auth_demo` builds warning-free on generic-array 0.14.9.
- The admin's change-password and TOTP pages refuse an impersonating operator instead of acting on user id 0, and `SessionUser` no longer looks up user 0 for an impersonation cookie.
- A pair from `JwtLifecycle::refresh` or `refresh_with` keeps the login's `iat`, so logout-all and a password change now end a refreshed chain. Before, each refresh stamped a new `iat`, and a refresh token kept working after logout-all.
- serde_json 1.0.157 or newer is required: older versions have published advisories (RawValue validation, stack overflow on deep input, non-UTF-8 error text).
- lettre 0.11.26 or newer is required: older versions have published advisories (`FileTransport` path traversal, quadratic line-ending conversion, predictable MIME boundaries on wasm).
- `migrate_embedded_v2` runs the framework's system chain first, as `dbmigrate apply` does, and takes one `embed_migrations!` folder per app; it left framework tables uncreated. It returns an `EmbeddedReport`.
- `#[derive(ViewSet)]` with `permissions(...)` compiles in the app's crate again; it built `ViewSetPerms` with a struct literal, which its `#[non_exhaustive]` forbids outside rustango.
- `admin_demo`'s committed system chain matches the framework models again; CI now fails when a fresh-DB migrate writes into the `admin_demo` or `showcase` tree.
- `check --deploy` collation advice says the pool's `utf8mb4_unicode_ci` connection collation only types literals and the database default decides `=` and `unique`; the MySQL docs say so too.
- A SQLite pool that times out opening its file is diagnosed as a busy or locked file (naming `database.pool_acquire_timeout_secs`), not "nothing is listening".
- `JwtLifecycle` tokens carry `iat`, so `JwtBackend` ends them on logout-all and on a password change; a token with no `iat` is refused everywhere.
- The tenancy `runserver` picks the registry's backend from the URL scheme, like every other tenancy command; with `postgres` on (a default feature) it opened a SQLite or MySQL registry as Postgres.
- `RESERVED_CLAIM_NAMES` covers every claim a verifier trusts (`iat`, `tenant`, `org_id`, `kind`, `pwf`, `sat`, `fam`); an app payload using one is refused at issue time.
- `JwtLifecycle::refresh_with` keeps the token's tenant binding and session claims; it dropped them, so a tenant route refused the new pair.
- `POST /api/auth/refresh` answers 503 with `Retry-After` when the JTI store fails a write, instead of a 401 that also ended the login's refresh chain.
- The mail doubles and form address check follow lettre 0.11.26 without `email-smtp`: they accept IP address literals (`a@[192.0.2.1]`, `a@[IPv6:2001:db8::1]`, `a@::1`) and refuse a domain over 254 bytes before IDNA mapping.
- The migrate lock check lets a check still waiting on its reply finish when the run ends; dropped mid-reply, it left the lock session out of step and a healthy run on a slow server reported "lock lost".
- `TenantMigrationOutcome::databases` lists the tenant's own database and its per-tenant siblings only, read off the tenant pool; it listed shared names no run writes, and resolved a database-mode tenant's URL secret again.
- `tenant_schema_on` on a bare connection to a Postgres database-mode tenant names the tenant by `current_database()`; it read the schema `public`.
- A `[tenancy.schema_aliases]` shared name must be a lowercase sibling name and never a reserved one (`public`, `sys`, `pg_*`, …), and a rendered sibling name is refused when reserved; grants and drops reached such names before.
- Every tenancy boot path, the manage verbs and `migrate_tenants` refuse a registry whose name the alias pattern matches; only the server build checked.
- The schema-alias names cache drops one entry at its cap instead of all of them.
- `#[rustango(schema = "…")]` over 63 bytes is a compile error; it compiled and failed at boot.
- `#[derive(Model)]` no longer emits `cfg(feature = "postgres")` into the app: its Postgres impls follow rustango's features, as MySQL and SQLite already did. An app without its own `postgres` feature failed with hundreds of `MaybePgFromRow` errors.
- `dbmigrate apply <app>:<id>` on a `database` alias runs that file and its ancestors only: pending files on the default database and on other aliases stay pending. They all ran before. A target on an alias reads that alias's ledger, so an applied one asks for `--allow-rollback` as with `--database`.
- `dbmigrate apply <id> --database <alias>` refuses a file of another database; it ran every pending file of `<alias>`.
- `dbmigrate apply <id>` naming a failed or stopped file resumes it; it answered "Nothing to apply." A ledger state a newer release wrote is refused.
- `dbmigrate apply` runs configured databases in `depends_on` order, not by name; databases that depend on each other are refused when the project loads.
- `dbmigrate apply --database <alias>` refuses, before it writes, a file whose `depends_on` names a file still pending on another database; it ran it anyway.
- `dbmigrate down --to` on a database with no ledger refuses without creating the ledger tables.
- `dbmigrate sql <id>` refuses an id two apps share, as `apply` does; it printed the first one.
- `dbmigrate squash --prune --app <app>` reads the ledger of the database the app runs on; for an alias app it read the default one and always refused.
- A fresh install leaves `on_fresh: "skip"` steps out on the normal path too, keeps that choice when a stopped install resumes, and records them as no-ops so a rollback never runs their `down`. Before, only the fleet's fast path skipped them.
- `adopt_column` over a column added by hand that no migration knows creates its missing indexes; it failed with "no column". The ledger's unit plan keeps naming the file's own ops.
- On SQLite, `apply --plan` and an online `check` no longer fail on a batched move over a table an earlier pending file creates; its row estimate is unknown.
- `tri_dialect_test!` gates each backend's tests on rustango's features, not the calling crate's; an app without its own backend features got no tests at all.

### Security

- Role and grant changes follow one rule: a non-superuser grants or revokes only codenames they hold, assigns only roles whose codenames they all hold, and never changes their own roles or grants. The admin, the grant helpers and `assign_role_tx` all apply it; a refusal is `TenancyError::GrantRefused`. Non-superusers cannot edit grant rows through admin inlines. Deleting or renaming a role is judged as revoking all its codenames, read before the delete cascades.
- Roles have a `managed` flag. Seeds (`get_or_create_role`) and SSO role maps use a role by name only when it is managed, and refuse an unmanaged one; only a superuser may create, rename, delete or change a managed role in the admin. `manage adopt-role` and `permissions::adopt_role` mark an existing role managed. Engine v2 adds the column in a new system step, `rustango_tenancy_role_managed`.
- Every role, role-permission, user-role and user-permission change leaves an audit row, written in the change's transaction and naming the grantor; racing calls that make the same row audit it once.
- The tenant admin lets a non-superuser in only with `auth.access_admin`; others get a 403. Opt out with `TenantAdminBuilder::require_access_admin(false)`, `server::Builder::admin_require_access_admin(false)` or `[admin] require_access_admin = false`.
- `mcp::router(pool)` and `mcp::tenant_router()` return an `UnauthedMcpRouter`, which mounts only behind the framework's `McpAuth` (`.with_auth(McpAuth::signed_in())`), a `.with_custom_auth(layer, "what it checks")`, or with `.allow_unauthenticated("reason")`.
- The database job queue uses only the job tables in its connection's own schema: a schema tenant without its own tables gets `JobError::TableMissing` instead of the tables a later search-path schema holds. `reclaim_stuck_jobs` and `purge_failed_jobs` check this too and return `JobError`.
- Per-user, per-key, per-header and custom rate-limit buckets count per tenant on both limiters, from the tenant the credential is bound to (`require_bearer` included), else the request's; with tenancy mounted and no tenant resolved they count apart, never in a bare user bucket. `require_bearer` now also sets the request's `TenantSlug`.
- `account_lockout`: `record_failure_for` / `is_locked_for` / `clear_for` take a `UserAccount` (`Tenant(tenant, id)` or `Global(id)`), so the same user id in two tenants never shares a lock. They replace the `_by_id` functions.
- Login limits check the per-IP limit before reserving the account, so one IP past its limit writes no account keys.
- Schema aliases: a per-tenant sibling name the rule's own pattern matches is refused for that tenant, templates may not put two captures side by side, and a new tenant whose own name an existing tenant's rule renders is refused even before that tenant claimed it, so one tenant's sibling can never be another tenant's database.
- Schema aliases on Postgres: a schema tenant's login is granted only the sibling schemas the registry claimed for that tenant. A tenant the rule gives no siblings never reads the claims, so a registry not yet migrated to the claims table still serves it.
- Schema aliases: the ORM refuses inserts, updates and deletes on a model on a shared name (`SchemaAliasError::SharedReadOnly`), so a shared MySQL login or `with_schema_tenant_roles(false)` cannot change rows every tenant reads. Engine v1 refuses a managed model on a shared name, or an FK into one, as engine v2 does.
- Schema aliases on MySQL: a claimed name has one owner on the server however its host is spelled (`localhost`, `127.0.0.1`), and a collision error no longer names the other tenant.
- Agent skills match permission and skill codenames exactly on every backend; on MySQL a codename that differed only in case (`POST.VIEW` for `post.view`) gave a personal key a skill its owner does not hold.
- `TenantAdminBuilder::build()` compiles only after `with_session(secret)` or `without_auth("reason")`; the reason is logged at boot. `server::Builder` and `Cli` are unchanged.
- On the prod tier `server::Builder` and `Cli` refuse to boot with a `HeaderResolver` that has neither `allow_only(..)` nor `allow_any_tenant("reason")` (`TenancyError::OpenHeaderResolver`).
- ViewSets read only JSON write bodies; any other `Content-Type`, or none, is a 415. `accept_forms()` (`#[viewset(accept_forms)]`) reads urlencoded again. JSON is matched on the media type, so `text/plain; x=application/json` is refused.
- The grant tables (`rustango_permissions`, `rustango_roles`, `rustango_role_permissions`, `rustango_user_roles`, `rustango_user_permissions`) are `admin_only`: a ViewSet or template view refuses to mount on them.
- `HttpClient` follows no redirects by default; `.redirects(n)` opts in. Once a chain leaves the first origin it carries no caller header; https to http hops and cross-origin 307/308 with a body are not followed. `.egress(Egress::public()?)` checks every URL, redirect targets included (`HttpError::Target`).
- `Jwks::decode` refuses a `Validation` with no audience (`JwtError::AudienceRequired`), before any fetch. JWKS key sets are cached per URL, egress policy and client hook, as discovery is.
- A tenant ViewSet answers 403 to a principal bound to no tenant, as the codename gates do. `resolve_subject` runs only for a principal bound to the routed tenant, and the subject is read only on that tenant.
- `ChainResolver::push` and `TenantAdminBuilder::build` panic on the prod tier for a `HeaderResolver` with no allow list, through the new `OrgResolver::check_boot`.
- The agent skill tables (`rustango_agent_skills`, `_skill_tools`, `_skill_permissions`, `_skill_resources`) are `admin_only`.
- `MediaPerms` reads grants from the routed tenant's database under a tenant context, not from the pool given at mount.
- `require_bearer` answers 403 when an outer layer bound another tenant, with the same check as `require_auth`.
- `Egress::tenant_allowed()` (`http-client`) for tenant-owned URLs: public addresses plus `RUSTANGO_TENANT_OUTBOUND_ALLOW`. `public_or_allowed()` is for operator-set URLs only.

## [0.90.0] — 2026-12-05

### Added

- `ExecError::is_not_found()` and `ExecError::db_code()` (SQLSTATE on PostgreSQL/MySQL, result code on SQLite), so callers need not match driver errors.
- `testkit::sql::{query, query_as, query_scalar, raw_sql}`: raw sqlx on SQL text built at run time, for tests.
- `manage check --templates [--dir <path>]...` loads the built-in templates and the app's template dirs and reports each syntax error and unknown name with its file and line; no database needed, non-zero exit on error.
- RELEASING.md states the stored-format policy for migration files, job rows, sessions and cookies; tests load files written by 0.69.0, 0.71.0 and 0.80.0.
- `templates::extensions::load_glob` loads templates into a Tera you set up first (a UTF-8 or UTF-16 BOM is not rendered), `EmailRenderer::from_tera` builds a renderer from it, and `default_filters::FILTERS` lists the built-in filters.

### Changed

- sqlx 0.9.1 (was 0.8). SQLite is the bundled 3.54 from `libsqlite3-sys` 0.39+ (RUSTSEC-2026-0459 fixed), built with unlock-notify as before; extension loading stays off. sqlx's MySQL RSA login is not built in: MySQL `caching_sha2_password` logins need TLS; a login refused for want of it is diagnosed as a TLS fault, and a MySQL database server saved with TLS `disable` gets a warning (`add-db-server`, `test-db-server`, the console).
- MySQL pools, registry and tenant, set the connection collation to `utf8mb4_unicode_ci`, as sqlx 0.8 did; a URL's `collation=` wins, and a non-utf8mb4 `charset=` keeps its own default.
- A PostgreSQL URL's `hostaddr` counts before `host` when pools, tenant databases and servers are matched, as under sqlx 0.8.
- Schema-scoped pools leave escaping the startup `search_path` to sqlx, and refuse a schema name holding a tab or line break.
- The `ensure_table*` helpers, the `orm::audit` pool functions, `PgJobQueue::reclaim_stuck_jobs*`, `run_ddl_idempotent`, `user_roles_qs_pool` and `PoolTx::commit` / `rollback` return `ExecError` instead of `sqlx::Error`; refusals keep their variant instead of becoming `Protocol` text.
- User-built config, options and settings structs are `#[non_exhaustive]` with `Default`/`new` and `with_*` setters from one internal macro; a guard test fails for a new one without the attribute.
- Templates render with Tera 2.4 (was 1.20); `rustango::templates::tera` re-exports it. User filters keep their signature through a JSON adapter. See UPGRADING.md for the template syntax changes.
- `html_tera()` registers every rustango filter and function and the `register_template_filter!` extensions, since Tera 2 checks names when templates load.
- `json_encode` (rustango's own, since Tera 2 dropped it) escapes `<`, `>`, `&`, U+2028 and U+2029 as `\uXXXX`, so `| safe` output inside `<script>` cannot close the element.
- The `default` feature set is slimmer: `postgres` plus `manage`, `admin`, `config`, `serializer`, `runserver`, `template_views` and `email`. `batteries` keeps the full old set, and the Cargo.toml comments give the measured crate counts.
- The minimum supported Rust version is now 1.94 (was 1.88). RELEASING.md states the MSRV policy: raised only in minor releases, never newer than N-2 stable.
- The ORM layer (`core`, `sql`, `query`, `migrate`, `orm`) no longer names `tenancy`, `api::openapi`, `i18n` or `email`: `m2m_changed`, admin writes and the mounted tenant resolver reach the upper layers through registered hooks. Public paths and behaviour are unchanged.
- Queued email jobs and webhook deliveries decode with their optional fields left out, so a later release can skip empty values in the row.
- reqwest is 0.13. TLS stays rustls on ring with pinned webpki roots (no aws-lc, no OS trust store); `deny.toml` bans `aws-lc-sys` and `aws-lc-rs`, and a guard test reads the lockfile.
- The reqwest hooks live in the semver-exempt `rustango::http::reqwest` (also `http_client::reqwest`): `client_builder()`, `client()`, `ClientConfig` and the `FromReqwest`, `WithHttp` and `WithClientConfig` traits.
- No public error type converts from `reqwest::Error` any more; `Egress::public()` and `public_or_allowed()` return `TargetError` (new `Client` variant) and `CheckedTarget::url()` returns `&str`.
- `jobs::Job`, `jobs::JobQueue` and `oauth2::ProviderLoader` use native async (`-> impl Future + Send`), no Box per call; traits used as `dyn` keep `#[async_trait]`, and a guard test holds the split. The `jobs` and `oauth2` features no longer pull `async-trait`, nor do generated projects.
- Tenancy code is generic over one sealed `TenantDb` trait (Postgres, MySQL, SQLite) instead of `sqlx::Database` plus `sql::Pool: From<sqlx::Pool<DB>>`. `database_pool_for_org` returns the pool itself, and a MySQL or SQLite `TenantPool` can no longer hold a schema-mode value.

### Fixed

- The admin login gate sent a signed-out visit to a nested admin root back to `{prefix}/`, which 404s; it now returns to the prefix.
- An admin create that left out a required column now names it in the error, and the admin logs a warning at boot for a form that omits a required column with no default.
- The examples' committed system migration chains are regenerated and match the framework models.
- Migrations engine v2: a ledger row whose plan a newer release wrote no longer breaks an older pod's boot or status mid-deploy; only resuming or rolling back that row is refused, naming the release to upgrade to.
- Migrations engine v2: a ledger state a newer release added no longer breaks an older pod's boot; boot leaves that row alone with a warning (refusing if its own files would run past it), status marks it `[?]`, and rollback or prune over it is refused.
- `rustango::migrate::make_data_migration`, `make_data_migration_in_scope` and `append_data_op` are no longer gated on the `postgres` feature.
- PostgreSQL errors no longer end in ` at line N` (sqlx 0.9 added the server's source line); driver error text matches 0.8 again.
- `cookbook_blog` passes its loaded settings to `Cli`, so `create-tenant` uses `[tenancy] apex_domain` from `config/default.toml`.
- A SQLite or MySQL tenancy `runserver` given a URL for a backend the build lacks names the missing Cargo feature instead of timing out.
- `dbmigrate --help` lists `apply --resume-forward`.
- The operator console's new-tenant form capitalises the `Database` and `Skip` labels.

### Removed

- `Cli::api` no longer injects the deprecated `Extension<sqlx::PgPool>`; handlers take `Extension<rustango::sql::Pool>`.
- The `rustango-orm-macros` crate; all its versions are yanked. Use the `Model`, `Form` and `embed_migrations!` re-exports of `rustango`.

### Deprecated

- `oauth2::ClientConfig`: use `rustango::http::reqwest::ClientConfig`.

Older versions, up to 0.80.0, are in [history/CHANGELOG.md](https://github.com/ujeenet/rustango/blob/main/history/CHANGELOG.md).
