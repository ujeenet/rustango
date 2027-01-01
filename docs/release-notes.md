# Release notes

Every user-visible change ships with a changelog entry. This page tells you in plain words what each new release brings, who needs it, and what can break. The changelog has every detail.

## Where the notes live

| What | Where | Best for |
|---|---|---|
| Full history, every version | [`CHANGELOG.md`](https://github.com/ujeenet/rustango/blob/main/CHANGELOG.md) | "when did this change, and what else moved with it" |
| One page per version | [GitHub Releases](https://github.com/ujeenet/rustango/releases) | "what is in the version I just upgraded to" |
| What is on the API right now | [docs.rs/rustango](https://docs.rs/rustango) | signatures, per-item docs |

The changelog is the source; a release page is the same content for a single version. Both are English only.

## How to read an entry

Entries are grouped under `Added`, `Changed`, `Fixed`, `Removed` and `Security`, newest version first, following [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

Two conventions worth knowing:

- **Entries say why, not just what.** An entry that changes behaviour explains what used to happen, because that is what tells you whether it affects you.
- **Older entries name an issue.** The number in brackets links the discussion that produced the change, which usually has more detail than the entry has room for.

## Releases

Newest first. Each entry links [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) for the steps and the GitHub release page for the full notes.

### 0.99.6 (2027-01-01)

A small repair release. There is no migration, and most apps change nothing. A few rules are stricter, so read [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0996) first. [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.99.6)

- **Azure files without a key.** `identity = "workload"` or `"managed"` in the disk settings signs in with the identity of the machine. No key sits in your settings, so none can leak. *For apps that store files in Azure.* See [Files](files.md#keys-of-a-disk).
- **Skills that follow your app.** `upsert_skill` at each start, or the command `update-skill`, brings the tools of an MCP skill up to date. Before, you could add tools, but not take one away or change the prompt. *For apps with AI agents.* See [MCP](mcp.md).
- **A trash for runtime tables.** `restore` brings a soft-deleted row back, and `force_delete` removes it for good. Queries also have `distinct`, `last`, `paginate` and row locks. *For apps where users build their own tables, with `rustango-dynmodels` 0.1.3.* See [Runtime models](runtime-models.md).
- **API docs that show the errors.** The OpenAPI document describes the JSON of every error answer, so a generated client can read it. *For apps with a REST API.* See [OpenAPI](openapi.md).
- **Moving to migrations v2 works with add-on tables.** When `rustango-dynmodels` or another library made its tables on the old engine, `dbmigrate apply` takes them over with their rows. Before, it stopped. *For projects that come from engine v1.* See [Migrations v2](migrations-v2.md#library-chains).
- **A trash for media files.** A file deleted in the admin can be restored, and `purge_orphans` removes the old ones from the storage too. *For apps with the media library.* See [Files](files.md).
- **Sign-ins survive a short outage.** When the identity provider is down, its last good keys keep working, for a day at most. *For SSO and for APIs that check tokens of another service.*
- **No news before it is true.** `m2m_changed` inside an `atomic` block is sent after the commit, and a rollback sends none. *For receivers of this signal.*
- **The same value kind on every database.** Window functions such as `sum_over` and `lag` give a `Decimal`, a date or an integer as the column has it. *For reports that read these values.* See [The ORM](orm.md).
- **A safer typed form.** `ModelFormFor` leaves out the fields only a superuser may set, as `ModelForm` does. *For forms on user models.*
- **MySQL repairs.** Nested `union` queries work inside `exists`, and the audit log no longer lists a decimal that did not change.

### 0.99.5 (2026-12-31)

A big repair release: more than 350 fixes, and new server settings. There is no migration, and most apps change nothing. Some rules are stricter, so read [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0995) first. [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.99.5)

- **Server settings in the settings file.** `[server] runtime` switches between the shared and the per-core server. `max_connections` and two timeouts sit next to it. *For everyone who tunes a server.* See [Speed tuning](speed-tuning.md#switch-and-switch-back).
- **Compression with one line.** `[server] compression_level` compresses the answers of your own routes. Level 1 is fast, level 9 is small. *For APIs with big JSON answers and no proxy that compresses.* Read the safety note first if you serve HTML forms. See [The compression level](speed-tuning.md#the-compression-level).
- **A calmer server.** Up to 4,096 clients can wait to connect, not 128, and a busy connection no longer misses the stop signal. *For servers with sudden crowds.*
- **The same answer on every database.** On SQLite, a `Decimal` divided by a whole number keeps its fraction: 7.00 / 2 is 3.5, not 3. Many functions, casts and filters that failed or differed on one database now agree. *For every app that computes in the database.* See [The ORM](orm.md).
- **A purge drops only its own database.** A tenant whose address comes from a template, or names no database, is checked too. *For apps with a database per tenant: update soon.*
- **Tenant changes are in the audit log** from the console, the registry admin, the command line and the webhook alike. *For operators.*
- **Safer sign-in.** A dead API key no longer locks out people who share its address, a failed identity provider no longer counts as a wrong try, and an expired sign-in form is shown again instead of a bare `403`. *For every app with a login.*
- **The admin keeps what you typed and says why.** Clearer refusals, a translations editor that saves only the cells you changed, and pages that fit a phone in the operator console. *For the people who use the admin.*
- **Migrations v2 go back more often.** A rollback with `undo` restores rows with generated or sealed columns, and the tenant commands take the flags their errors name. *For projects on the new engine.*
- **Names are checked by the compiler.** A misspelled field or widget in `admin(...)` does not compile. Before, it was dropped without a word. *For every model.*
- **Safer exports and links.** CSV exports defuse more kinds of formula, a download keeps its name in any alphabet, and outbound calls refuse more addresses that are not public. *For exports, webhooks and links from users.*

### 0.99.4 (2026-12-28)

A speed release. Nothing in your code changes, and there is no migration. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0994) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.99.4)

- **A faster server.** In our test on 4 cores, an app started with `Cli` and the usual security settings answered 34% more small requests per second than on 0.99.3. There is nothing to set. *For every `Cli` app.*
- **One runtime per core.** `RUSTANGO_SERVE_RUNTIME=per-core` gives each CPU core its own part of the server and of the database pool. In the same test, requests with one PostgreSQL query were 18% faster than on 0.99.3. It is off by default and does not run on Windows: read the rules first. *For busy servers whose handlers never block.* See [Speed tuning](speed-tuning.md).
- **Fewer database statements.** A ViewSet answers a create or an update from the row the database returns, and the last page of a list sends no `COUNT`. *For PostgreSQL and SQLite; the `COUNT` also on MySQL.*
- **Idle job workers ask less.** The workers of one queue share one look per `poll_interval`. *For the database job queue.* See [Jobs](jobs.md).
- **A dropped database connection fails one request, not two.** *For every app after a database restart.*
- **Tenants made at the same time no longer fail on MySQL.** Before, two edits could end in a deadlock. *For apps with tenants on MySQL or MariaDB.*

### 0.99.3 (2026-12-28)

A small release with ready-made HTML pages, a language switch, a faster server and an admin that is easier to read. Nothing in your code changes, and there is no migration. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0993) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.99.3)

- **HTML pages from one command.** `make:views Post` writes the list, detail, create, edit and delete pages of a model, with their templates. Writing needs a login. *For projects with HTML.* See [HTML views](html-views.md).
- **A language switch.** `set_language_router` remembers the language a visitor picks, and templates know it as `LANG` and `LANG_DIR`. *For apps in more than one language.* See [Languages](i18n.md).
- **The audit log reads like a list.** One line per changed field, such as `price: 10 → 12`; the JSON is one click away. *For every admin.* See [The admin](admin.md).
- **Quiet users can be signed out.** Set `[admin] session_timeout_minutes`. It is off by default. *For the admin and the tenant admin.*
- **Less typing for permissions.** The codename field suggests the names your admin knows. *For apps with tenants.*
- **A link to the right docs.** The admin links the docs of your rustango version after sign-in; `[admin] docs_link` changes or hides it.
- **More in the ORM.** A shared row lock (`for_share`), `json_contains` on SQLite, SQL with its values for your logs (`to_sql_with_binds`), and `sin`, `cos` and other math functions. SQLite has only `radians` and `degrees`. See [The ORM](orm.md).
- **A faster server.** In our test on 6 cores, an app started with `AppBuilder` answered 17% more small requests per second than on 0.99.2, and 15% more when clients reconnect often. There is nothing to set. See [Speed tuning](speed-tuning.md).
- **Your own template helpers can print HTML** with `adapt_filter_safe` and `adapt_function_safe`.
- **The telemetry hook is final.** `rustango::observe` is covered by the [stability promise](stability.md).

### 0.99.2 (2026-12-26)

A release for the first hour with Rustango: a start page, better generators, and telemetry that you turn on with one line. It also repairs several tenant commands. Only apps that use `rustango-telemetry` 0.1 have code to change. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0992) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.99.2)

- **A new project opens with a start page.** It shows your first model, its table, its admin page and its API. In production it only says that the app runs. *For new projects, or with `Cli::with_welcome()`.* See [Getting started](getting-started.md).
- **Generators do the last step too.** `make:viewset` lists the fields of your model and leaves out secrets, and every `make:*` command adds its module to `src/lib.rs`. The new API is open to read until you add a guard. *For every project.* See [Scaffolding](scaffolding.md).
- **Telemetry without wrappers.** `init()` traces requests, jobs, scheduled tasks, cache, files, mail and sign-ins. A job links back to the request that sent it. *For `rustango-telemetry` 0.2; apps on 0.1 remove their wrappers.* See [Telemetry](telemetry.md).
- **A new project can start with telemetry.** `cargo rustango new --telemetry` sets it up. *For new projects.*
- **A new guide:** [Coming from Django](coming-from-django.md).
- **The admin is easier to read.** Short text fields have one line, and lists show dates as `2026-01-31 14:05:09 UTC`. *For every admin.*
- **One broken tenant row no longer stops the others.** Migrate, create, `ensure-tenant-roles` and `reseal-tenant-secrets` go on with the rest. *For apps with tenants.*
- **Moving a tenant is safer.** A move that fails late cleans up, so you can run it again, and `--dry-run` runs every check of the real move. *For `migrate-tenant-storage`.*
- **The audit log says "update" when it was one.** On PostgreSQL, an upsert of a row that somebody else had just added was logged as "create". *For audited runtime tables.*

### 0.99.1 (2026-12-25)

A small release that repairs upgrades of apps with tenants, two problems of background jobs, and some wrong server errors. Nothing in your code changes. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0991) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.99.1)

- **Old tenant projects upgrade again.** From a version before 0.96, `dbmigrate apply` failed on a missing column. *For apps with tenants on migrations engine v2.*
- **Tenants with their own database login upgrade the first time.** From 0.96–0.98, the first migrate to 0.99.0 failed for each of these tenants, and only a second one worked. *For tenants made on a saved database server, on migrations engine v2.*
- **SQLite and MySQL tenants are no longer refused.** An old row could say `postgres`. Migrating corrects it. *For apps with tenants on SQLite or MySQL.*
- **A clear message at start.** If the registry database is not migrated yet, the app says so and names the command. *For every app with tenants.*
- **One dead database server no longer slows the others.** Jobs of a tenant whose database is a bit slow could wait a minute behind tenants whose database did not answer at all. *For apps with one database per customer and background jobs.*
- **SQLite: migrate while workers run.** A worker could lose its connection when `migrate` added columns to the job table, and its job waited. *For job queues on SQLite.*
- **"Try again" in place of a server error.** A write that another one got in the way of, or a database that is away for a moment, now answers 503 with `Retry-After` in three more cases. Newer MariaDB servers report such a conflict in a new way, and `atomic_retry` knows it now. *For APIs, audited models and MariaDB.*
- **Moving a tenant into a schema leaves nothing behind.** If its database has tables outside `public`, the move now stops and names them. *For `migrate-tenant-storage` on PostgreSQL.*
- **A CSV import that starts twice saves each row once.** Before, two workers starting the same import at one moment could save its first rows twice. *For `rustango-dynmodels` with `resume_as`.*

### 0.99.0 (2026-12-24)

This is the last release that may break your code before 1.0. API errors become clear and the same everywhere, you can trace slow requests, and runtime models move to their own crate. Read the "can break" list before you upgrade. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0990) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.99.0)

What is new, and who needs it:

- **Clear API errors.** A missing row is a 404, a duplicate a 409, and a busy or broken database a 503 with `Retry-After`. Every code is in the enum `ErrorCode`. The text of a server error goes to the log, never to the client. A browser gets an HTML error page. *For every API.* Guide: [Errors](api-conventions.md#errors).
- **See where the time goes.** The new crate `rustango-telemetry` sends a trace for each request, job and query to tools such as Jaeger or Prometheus. It works with many pods and one server alike. *For finding slow pages.* Guide: [Telemetry](telemetry.md).
- **Runtime models in their own crate.** Tables your users define at run time now live in `rustango-dynmodels`, with totals and groups. *For apps where users build their own tables.* Guide: [Runtime models](runtime-models.md#totals-and-groups).
- **Let users build their own tables.** `TableEditor` makes real tables while the app runs: columns, relations, indexes and rules. It asks before data is lost, and it writes down who changed what. Your code can find a row or make it, and write many rows in one call. The feature `console` gives people admin pages for all of it, also for formulas and for CSV files, so they need no code. *For a data warehouse, or for "custom objects".* Guide: [Build a data warehouse](data-warehouse.md).
- **Save a question, keep its answer.** A view shows what your users asked, always fresh. A summary table keeps the answer, and a job refreshes it at night. *For reports over many rows.* Guide: [Save a question as a view](data-warehouse.md#save-a-question-as-a-view).
- **Name a formula, keep old rows.** Write `margin(price, cost)` once and call it in every column, rule and view. The database can also note the time of each change and keep every old version of a row, whoever writes. *For prices that change, and numbers that must agree.* Guide: [Let the database write by itself](data-warehouse.md#let-the-database-write-by-itself).
- **Reports in one query.** Add up a formula such as price times quantity, and group by week, month or quarter, on any database. *For dashboards and sales reports.* Guide: [Totals over a formula](orm.md#totals-over-a-formula) and [Sales per month](orm.md#sales-per-month-date-buckets).
- **The database address in parts.** Set `DB_HOST`, `DB_USER`, `DB_PASSWORD` and `DB_NAME`, or `[database]` keys, in place of one long URL. *For Kubernetes and secret stores.* Guide: [Where the database is](database-tuning.md#where-the-database-is).
- **Admin lists sort by a click** on a column header, and forms show a foreign key as a list to pick from. Guide: [The list view](admin.md#the-list-view).
- **Shared ViewSet limits.** A throttle counts per signed-in user and is shared by all servers when you have a shared cache. Guide: [Permissions and throttling](viewsets.md#permissions-and-throttling).
- **Create a tenant from its name.** Type "Acme Inc" and rustango picks the slug, the database name and the server. Your own rule decides how databases are named, and your app can set up more after the create, such as a second database. New tenant and Purge are in the registry admin too. *For apps with one database per customer.* Guide: [Create a tenant from its name](tenant-databases.md#7-create-a-tenant-from-its-name).
- **Safer tenant purge.** A purge no longer waits forever for a lock, and it deletes files only after the database is gone. Guide: [Purge a tenant](tenant-databases.md#6-purge-a-tenant).
- **Two people, one admin page.** When you save a parent, child rows you did not touch keep what someone else changed. Errors are in plain words, next to the field. Guide: [Inlines](admin.md#inlines).
- **Secrets in the address stay out of the log.** List path shapes such as `/t/{token}` in `[audit] redact_paths`. Guide: [Logging](logging.md).
- **Many fixes** for MySQL and MariaDB indexes, sums, migrations that stopped part way, and the audit log. See the changelog.

What can break:

- **Cookies are `Secure`** unless `RUSTANGO_ENV` is `dev` or `test`. Set it on your laptop. Guide: [Secure cookies](security.md#secure-cookies).
- **`trunc_month` and friends are now `bucket`,** and give a date on every database.
- **Runtime models moved.** Add the crate `rustango-dynmodels` and change `rustango::dynmodel` paths.
- **`DB_HOST` and friends win over `DATABASE_URL`** when all of them are set.
- **Use `rustango::env::load_dotenv()`** in place of `dotenvy::dotenv()`.
- **Data steps get a new hash.** Run `apply` once with 0.99.0 before you change the compiler or reformat a step. Finish partial or failed steps before you upgrade.
- **Run `migrate` before you start the new version** if you have tenants. It adds one column to the registry; without it, creating or purging a tenant on a saved server fails.
- **A job that could not be stored is `JobError::Store`,** not `JobError::Queue`.
- **Queue names match exactly on MySQL and MariaDB.** `Reports` and `reports` are now two queues.
- **A text array in JSON takes only strings,** on PostgreSQL. `null` or `5` inside it is a 400.
- **`ModelForm::for_update` fails when the row is gone.** Before, it said the save worked.
- **Wrong command arguments exit with 65.** Scripts that check for 1 need a change.
- **Some ViewSets refuse to mount:** a cursor on a `requires_perm` column, or a writable many-to-many over a link table with a soft delete.

### 0.98.0 (2026-12-21)

This release is about background work you can watch, and about apps that run on several servers. APIs also learn many new tricks. Read the "can break" list before you upgrade. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0980) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.98.0)

What is new, and who needs it:

- **A Jobs page in the admin.** See which jobs wait, run or failed. Try a failed job again, cancel one or delete one. Private job data stays hidden. *For every app with background jobs.* Guide: [The Jobs page](jobs.md#the-jobs-page-in-the-admin).
- **Run history.** Switch it on, and rustango writes down each run of a job: when it started, when it finished, how long it took and how it ended. Old runs are deleted by themselves. *For the question "did last night's report run?"* Guide: [Run history](jobs.md#run-history-when-did-it-run-and-how-long).
- **Schedules you can edit in the admin.** "Every day at 6:00 in Paris" becomes a row in the database, not a line of code. This is a separate crate, `rustango-schedules`. It is on crates.io as version 0.1. Guide: [Schedules](schedules.md).
- **Limits for jobs.** "At most two exports at a time for one customer", counted over all your servers. Jobs can also go to named queues, so slow work does not block fast work. *For apps with many customers.* Guides: [Named queues](jobs.md#named-queues), [Limits](jobs.md#limits-over-all-processes).
- **Live events across servers, on any database.** A user is connected to server A, the change happens on server B, and the user still sees it at once or about a second later. You do not need Redis. *For live pages on more than one server.* Guide: [Across processes](websockets.md#across-processes).
- **Locks and shared limits.** Wait for a lock, or let only a few in at a time (a *semaphore*, like a car park with ten places). *For work that must not run twice at once.* Guide: [Sharing work between pods](caching.md#sharing-work-between-pods).
- **More from a ViewSet.** Your own buttons such as "publish", comments under a post, delete many rows at once, a nice name in the URL, many-to-many links in the body, your code before and after a save, and a different JSON shape for the list and the detail. *For every JSON API.* Guides: [Custom actions](viewsets.md#custom-actions-beyond-crud), [Write hooks](viewsets.md#run-your-own-code-when-a-row-is-saved-write_hooks), [A serializer per action](viewsets.md#a-serializer-per-action).
- **Your own page inside the admin.** It has the same frame and the same permission checks as the other pages. Guide: [A custom page](admin.md#a-custom-page-inside-the-admin-frame).
- **Azure without passwords.** One login for all Azure services, renewed for you. Guide: [Signing in to Azure](files.md#signing-in-to-azure-azurecredential).
- **Do something for every tenant.** `--all-tenants` runs a command once per customer, and `Cli::on_tenant_migrated` runs your function after a customer's tables are updated. Guides: [Multi-tenancy](tenancy.md#do-something-after-a-tenant-migrates), [Commands](manage.md).
- **Health checks for workers.** `run-workers --probe-addr` answers "are you alive?" also without a web server. *For Kubernetes.* Guide: [Probes](jobs.md#probes-for-run-workers).
- **Faster.** Turning rows into structs is about twice as fast on PostgreSQL and 1.8 times on MySQL. There is nothing to do.
- **New to the framework?** A new page, [Architecture](architecture.md), shows the parts of an app and where your code goes. AI agents get [short cards](ai-agents.md) of their own.

What can break:

- **Run `migrate` before you start the new version.** It adds columns to the job tables and a few new, empty tables. Update all your workers before you use job limits.
- **Live events on PostgreSQL.** `PgEventBus::connect` is now `connect_postgres`. While you deploy, old and new servers do not hear each other.
- **Missing SQLite files.** The server no longer makes an empty database when a tenant's file is gone. You get a clear error.
- **Azure and secrets.** `AzureIdentity` moved to `rustango::azure`, and a missing secret is now the error `NotFound`.
- **Tenants on engine v2.** Run `seed-permissions` once.
- **Your own `--all-tenants` flag.** If one of your commands already has a flag with this name, rename it.

### 0.97.2 (2026-12-19)

A small and safe update: faster requests and one migration fix. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0972) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.97.2)

- **Faster.** A signed-in request asks the database once for the session and the user, not twice. The server needs less memory work for every request. Everyone gets this; there is nothing to do.
- **Fixed: `dbmigrate make` after `dbmigrate adopt`.** It could stop with "already exists" when one of your models points at a framework table, such as `rustango_users`. If you saw that error, take this version. You do not have to adopt again.
- **Can break:** only SQLite apps that read SQLite's own memory numbers. Those numbers are now off in every rustango pool. Set `RUSTANGO_DB_SQLITE_MEMORY_STATS=true` to turn them on.

### 0.97.1 (2026-12-18)

Better guides, no code change. [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.97.1)

- New page: [Coming from Laravel](coming-from-laravel.md).
- [Account flows](auth-flows.md#complete-example-one-database) has a complete app for password reset, email verification and magic links. [Testing](testing.md#a-signed-in-test-single-database) has a complete signed-in test. [HTML views](html-views.md#pages-in-a-single-database-app) explains apps with one database.
- **Can break:** nothing.

### 0.97.0 (2026-12-18)

The biggest release of December. Read the "can break" list before you upgrade. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0970) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.97.0)

What is new, and who needs it:

- **Dynamic models** (also called runtime models). Use a table that your code did not know when it was compiled: a table your customer designed, or one from another program. You get normal queries, writes and REST endpoints, without a struct and without SQL. *For apps with custom objects, or beside an old database.* Guide: [Runtime models](runtime-models.md).
- **Jobs and mail are wired for you.** `Cli::jobs` builds your job queue, `Cli::scheduler` your repeating tasks, and `Cli::mailer` one mailer for the whole app. `manage run-workers` runs the jobs without a web server, so you can put them in their own pod. *For every app with background work.* Guide: [Background jobs](jobs.md#a-job-that-reads-the-database).
- **Sealed job payloads.** A job can keep its data encrypted in the database. Queued emails do this by themselves. *For jobs that carry tokens or personal data.* Guide: [Sealed payloads](jobs.md#sealed-payloads-keep-a-jobs-data-secret).
- **One error format.** Every error the framework answers has the same JSON shape. You can choose RFC 7807 or write your own. The extractors `rustango::http::{Json, Form, Query, Path}` give a bad request that shape in your handlers too. *For every API.* Guide: [One error format](api-conventions.md#one-error-format).
- **Stricter write bodies.** `ViewSet::strict_bodies(true)` answers 400 when a client sends a key you do not have, such as `titel`. *For APIs that want to catch client typos.* Guide: [ViewSet builder](viewsets.md#builder-reference).
- **Filters inside JSON columns.** `filter("data__user__age__gte", 18)` looks into a JSON document. `filter_json_paths` opens chosen paths to the query string. *For models with a JSON column.* Guides: [ORM](orm.md#key-path-lookups), [ViewSets](viewsets.md#filtering-search-and-ordering).
- **Staff logins for the single-database admin.** With the feature `admin-staff`, people who are not superusers can sign in and see only what their roles allow. *For teams that share one admin.* Guide: [Staff access](admin.md#staff-access).
- **Permissions from your own tables.** A `PermissionSource` tells rustango what a user may do, so you do not copy your roles. *For apps that already have roles.* Guide: [Grants from your own tables](auth-backends.md#grants-from-your-own-tables).
- **Redirect to a named page after a save.** `.success_url("post-detail")` sends the browser to the page of the new row. *For HTML forms.* Guide: [Named URLs](html-views.md#links-between-pages-named-urls).
- **Its own connection pool**, with fewer trips to the database. Guide: [The pool types](database-tuning.md#the-pool-types).
- **`[auth.jwt] issuer` and `audience`** put your app's name in every token and refuse tokens of others. Guide: [JWT auth API](auth-jwt-api.md).

What can break:

- **Pool types.** Write `rustango::sql::PgPool` where you wrote `sqlx::PgPool` (the same for MySQL and SQLite).
- **Error bodies.** An unknown path, a wrong method and a crash now answer JSON, not an empty or plain-text body. The fields of `ApiError` are private: call `status()`, `code()`, `message()`.
- **The prod tier is stricter.** It does not start with a mailer or a login lock that lives in one process only.
- **Emails need a key.** Set `RUSTANGO_SECRET_KEY` before you queue emails in the database, and empty the email queue before you upgrade.
- **SQLite.** It saves faster, but a power cut can lose the last saves. Raw SQL must write text in single quotes.
- **403, not 404**, when a signed-in admin user may not view a table.
- **`json_path`** takes a `JsonAs` instead of `true` / `false`.

### 0.96.0 (2026-12-16)

The release for tenants, sign-in and the new admin look. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0960) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.96.0)

What is new, and who needs it:

- **A new admin.** New look, phone layout, breadcrumbs, and your own colour or stylesheet. *For everyone with the admin.* Guide: [Theming and branding](admin.md#theming-and-branding).
- **Jobs for every tenant.** `TenantJobs` runs the jobs of all tenants with one shared number of workers. New tenants get workers without a restart. *For multi-tenant apps.* Guide: [Jobs under multi-tenancy](jobs.md#jobs-under-multi-tenancy).
- **Two-factor sign-in for tenant users.** They add an authenticator app at `/account/totp`. *For tenant apps with the `totp` feature.* Guide: [Two-factor auth](security.md#adding-two-factor-auth-totp).
- **More single sign-on.** Approve new accounts by hand, run a hook before a sign-up, choose providers per sign-in page, sign in from your own frontend, and use one callback address for all tenants. *For apps with SSO.* Guide: [SSO](sso.md).
- **A database login for each tenant**, with a password that is computed and never stored. *For tenants on a saved database server.* Guide: [A tenant's own login](tenant-databases.md#5-a-tenants-own-login).
- **Many-to-many through your own model.** The link table can have more columns, such as "added by". *For links that carry data.* Guide: [Many-to-many through a model](models.md#many-to-many-through-a-model).
- **Who may open the tenant admin.** `ConsoleAccess` has three rules. Guide: [Authentication](admin.md#authentication).
- **Tests with two tenants.** `two_tenants_test!` gives you two tenants with different data, to prove that nothing leaks. *For tenant apps and library authors.* Guide: [Two tenants, every mode](testing.md#two-tenants-every-mode).
- **Libraries can ship migrations.** *For authors of add-on crates.* Guide: [Library chains](migrations-v2.md#library-chains).
- **A required column without downtime.** `make --fill` makes two files, so old code keeps working during the deploy. Guide: [Adding a required column](migrations-v2.md#adding-a-required-column).

What can break:

- **Run `migrate`.** Users, tenants and SSO rows have new columns, and the job tables are made for you.
- **The tenant admin needs `auth.access_admin`.** A user without it now gets no session there. Give your SSO users a role that has it.
- **Job queue traits.** `register` is on `JobRegistry` and `dispatch` on `JobSink`: import the one you call. A `register_with` closure takes `(job, ctx)`.
- **`rotate-tenant-password` is gone.** Use `ensure-tenant-roles`.
- **A tenant URL template without a user** now logs in as each tenant's own login. Run `ensure-tenant-roles` first, or put the shared user in the template.

### 0.95.0 (2026-12-12)

The last release that breaks the API before 1.0.0. Thanks to Aleksandr Pastukhanov, who led migrations engine v2. [Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0950) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.95.0)

- Upgrade step: roles have a `managed` flag, false on existing rows. After `migrate`, run `manage adopt-role <tenant> <name>` for each role your seeds or SSO role maps name.
- Engine v2 is the default migration engine. Engine v1 is frozen for 1.x: bug fixes only, and MariaDB projects stay on it.
- Schema aliases: `#[rustango(schema = "...")]` puts a model on a table in another database or schema, resolved per tenant through `[tenancy.schema_aliases]`.
- One grant rule: a non-superuser grants only codenames they hold. Grant changes are audited, and the grant helpers take a `Grantor`.
- Secure defaults: the tenant admin needs `auth.access_admin`, the MCP routers need an explicit auth choice, and the grant tables are `admin_only`.

### 0.90.0 (2026-12-05)

[Upgrading](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md#0900) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.90.0)

- sqlx 0.9, Tera 2 and reqwest 0.13. The minimum Rust version is 1.94.
- The default feature set is slimmer. `batteries` keeps the full old set.
- Tenancy code is generic over one sealed `TenantDb` trait (Postgres, MySQL, SQLite).
- `ExecError::is_not_found()` and `ExecError::db_code()` replace matching on driver errors.
- `manage check --templates` reports template syntax errors with file and line, without a database.

### 0.80.0 (2026-12-04)

[Upgrading](https://github.com/ujeenet/rustango/blob/main/history/UPGRADING.md#0800) · [Release page](https://github.com/ujeenet/rustango/releases/tag/v0.80.0)

- Root modules moved into groups (`testkit`, `text`, `crypto`, `middleware`, `http`, `templates`, `api`, `orm`, `auth`). The old paths are deprecated.
- Every deprecated item from earlier releases is removed.
- Public enums and output-only structs are `#[non_exhaustive]`.
- The permission API takes typed ids, `UserId` and `RoleId`.
- JWT revocations default to a shared database store, so a logout reaches every replica.

## Versioning

The project follows [SemVer](https://semver.org/) from 1.0.0. What that promises, and what it leaves out, is on [Stability](stability.md): patches fix bugs only, minors add features and deprecate, and breaking changes wait for a major.

Before 1.0.0 (the 0.x releases) a minor version can still change an API. 0.95.0 is the last release meant to break the API, and every break in the 0.9x releases is listed with its fix in [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md). Pin a version you have tested rather than a range.

Two versions were yanked. `0.51.0` and `0.51.1` promised a migration reconcile that never fired against a real database; upgrade straight to `0.51.2` or later, which fixes both. See [Migrations](migrations.md) for what to do if you are on one of them.

## Upgrading

Bump the pin, run your tests, and read the `Changed` and `Removed` entries for every version you skipped — not just the one you land on. Most upgrades are a version bump and nothing else.

If a model changed, `cargo run -- dbmigrate make --check` (engine v1: `makemigrations`) shows you what moved before anything touches the database.
