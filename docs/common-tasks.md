# Common tasks

Short answers to "how do I …?". Each answer is one line and links to the page
with the code. The pages assume the app from
[Getting started](getting-started.md).

## Table of contents

- [Tasks](#tasks)
- [More recipes: the cookbook](#more-recipes-the-cookbook)

## Tasks

| Task | Answer | Read |
|---|---|---|
| Know where my code goes (model, view, service, URL) | Each layer has one job. The page has a table: "I want to ..., put it in ...". | [Architecture](architecture.md#where-does-my-code-go) |
| Sign up a user | Check the password with `passwords::strength_score`, hash it with `passwords::hash`, and store the hash on the user row. | [Getting started, Step 14](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication) · [Hashing on signup](auth-passwords.md#hashing-on-signup) |
| Log in | Check the password with `passwords::verify`, then start a session or issue a JWT. | [Getting started, Step 14](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication) · [Verifying on login](auth-passwords.md#verifying-on-login) · [Sessions](auth-sessions.md) |
| Reset a password | `PasswordReset::issue` makes a signed link to email. `confirm_password_reset_single_use_into` checks it once and stores the new hash in your user table. | [Password reset](auth-flows.md#password-reset) · [Complete example](auth-flows.md#complete-example-one-database) |
| Verify an email address | `EmailVerification::issue` makes a signed link. On click, `verify_single_use` gives back the user id and the address; you set your own "verified" column. | [Email verification](auth-flows.md#email-verification) · [Complete example](auth-flows.md#complete-example-one-database) |
| Sign in with a one-time code | For the 6-digit code from an authenticator app, check it with `totp::verify`. For an emailed one-click link, use `MagicLink` and `verify_single_use`. | [Two-factor auth (TOTP)](security.md#adding-two-factor-auth-totp) · [Magic-link login](auth-flows.md#magic-link-login) |
| Upload to S3 from the browser | `MediaManager::begin_upload` returns a presigned PUT. The browser sends the file straight to the bucket with every header in `ticket.headers`, so the bucket's CORS rule must allow them. | [The media library](files.md#the-media-library) · [S3-compatible storage](files.md#production-s3-compatible-storage) |
| Upload a file | `save_uploads` checks the file and writes it to a `Storage`; you save the returned key on a model. | [Upload an avatar, end to end](files.md#upload-an-avatar-end-to-end) |
| List the files in a storage folder | `storage.list("invoices/2026/", None, 100)` gives one page of files; pass `page.next` back for the next page. | [Save, load, and serve files](files.md#step-2--save-load-and-serve-files) |
| Sales per month, week or quarter; revenue as price times quantity | `.aggregate().group_by_expr("month", bucket(Sale::placed_at.f(), DateKind::Month)).annotate("revenue", sum(Sale::price.f() * Sale::qty).into())`. The database does the math. | [Sales per month](orm.md#sales-per-month-date-buckets) |
| Use a table my code does not know (custom objects, dynamic models) | `DynModel::reflect` builds a model from a live table. You query and write it like a normal model, with no SQL. In the add-on crate `rustango-dynmodels`. | [Runtime models](runtime-models.md) |
| Count or sum the rows of such a table, for example orders per status | `orders.objects().values(&["status"]).annotate("n", count_all())`, then `having`, `order_by` and `fetch`. | [Runtime models: totals](runtime-models.md#totals-and-groups) |
| Bring back a deleted row of such a table | `orders.restore(id, &pool)`; `orders.objects().only_trashed()` lists the deleted ones, `force_delete` deletes one for good. Needs `ReflectOptions::soft_delete`. | [Runtime models: the trash](runtime-models.md#the-trash) |
| Let my customers make tables in the admin | `Console::new("ud_")?.install()?` adds the page "Warehouse" and serves the rows in the normal admin pages. In `rustango-dynmodels`, feature `console`. | [Runtime models: admin](runtime-models.md#pages-in-the-admin) |
| Let people import and export rows as CSV files in the admin | `Console::new("ud_")?.storage(disk)`, then `.jobs(&queue).await` and `.install()?`. The buttons are above the rows of each runtime table; a worker does the import. | [Import and export rows](data-warehouse.md#import-and-export-rows) |
| Let my users make their own tables, with columns, relations and indexes | `TableEditor::create` makes a real table from a spec, `add_column` and friends change it, and `history` tells who did it. In `rustango-dynmodels`, feature `tables`. For ready pages in the admin, turn on the feature `console`. | [Build a data warehouse](data-warehouse.md) |
| Use one formula in many places, or keep old versions of a row | `create_function` gives a formula a name, `keep_old_rows` lets the database copy each row before it changes, `set_touched` notes the time. In `rustango-dynmodels`, feature `tables`. | [Formula with a name](data-warehouse.md#give-a-formula-a-name) · [Old versions](data-warehouse.md#keep-old-versions-of-a-row) |
| Save a report that my users built, and refresh its numbers at night | `create_view` saves a question, `create_summary` keeps its answer, and the job `RefreshSummary` fills it again. In `rustango-dynmodels`, features `tables` and `jobs`. | [Views](data-warehouse.md#save-a-question-as-a-view) · [Summary tables](data-warehouse.md#keep-the-answer-in-a-summary-table) |
| Find a row or make it, without a double one | `get_or_create(&by, &defaults, pool)` gives the row and says if it is new. Many rows: `insert_missing`, `upsert_many`, `update_many`. In `rustango-dynmodels`. | [Data warehouse: find it, or make it](data-warehouse.md#find-it-or-make-it) |
| Give a REST API to tables my customers create | A `DynRouter` reads the table name from the URL and serves only the tables you allow. | [Runtime models: REST](runtime-models.md#rest-endpoints) |
| Filter on a key inside a JSON column | Write the path with two underscores: `.filter("data__user__age__gte", 18)`. In an API, open a path with `filter_json_paths`. | [Key-path lookups](orm.md#key-path-lookups) · [ViewSet filters](viewsets.md#filtering-search-and-ordering) |
| Add a "publish" button to an API | Call `.detail_action(..)` on the `ViewSet`: your code runs after the permission and row checks. | [Custom actions](viewsets.md#custom-actions-beyond-crud) |
| Put comments under a post in the URL | Call `.nested_under(Nested::new(..))` on the comments' `ViewSet`. | [Nested routes](viewsets.md#nested_under-rows-under-a-parent-row) |
| Delete many rows with one API call | Call `.bulk_destroy(100)` on the `ViewSet`, then `DELETE /api/posts?id__in=1,2,3`. | [Bulk delete](viewsets.md#bulk_destroy-delete-many-rows-at-once) |
| Set tags or other many-to-many links from the API | Mark the serializer field `many(writable)`; the body holds the keys. | [Links in the body](viewsets.md#many-to-many-links-in-the-body-manywritable) |
| Use a slug instead of a number in the URL | Call `.lookup_field("slug")` on the `ViewSet`. | [lookup_field](viewsets.md#lookup_field-a-nice-url-instead-of-a-number) |
| Show a count per row without one query per row | Use `computed_batch` on the serializer field. | [One query for the page](serializers.md#one-query-for-the-whole-page-computed_batch) |
| Refuse unknown keys in a request body | Call `.strict_bodies(true)` on the `ViewSet`: a wrong key is a 400 that names it. | [ViewSet builder](viewsets.md#builder-reference) |
| Give every API error the same JSON shape | It is on by default. Extract with `rustango::http::{Json, Form, Query, Path}`, so a bad body has it too. | [One error format](api-conventions.md#one-error-format) |
| Go to the new row's page after a form is saved | Give `success_url` a route name: `.success_url("post-detail")`. | [Named URLs](html-views.md#links-between-pages-named-urls) |
| Let staff into the admin without making them superusers | Turn on `admin-staff`, make a role with `create-admin-role`, and give it with `grant-admin-role`. | [Staff access](admin.md#staff-access) |
| Use my own role tables for permissions | Implement `PermissionSource` and pass it to `Cli::with_grant_source`. | [Grants from your own tables](auth-backends.md#grants-from-your-own-tables) |
| Put my own data in a JWT and read it back | `encode_claims` signs your struct and `decode_claims` checks the token and gives the struct back. | [Your own claims struct](auth-jwt.md#your-own-claims-struct) |
| Send an email | Build an `Email`, pick a mailer, and call `email.send(&mailer)`. | [Sending email](email.md#step-1--build-an-email) |
| Use one mailer in the whole app | Set `[mail] backend`, or call `Cli::mailer`. Every handler and job gets it. | [Send from a handler](email.md#send-from-a-handler) |
| Run a background job | Implement `Job`, register it on a queue in `Cli::jobs`, and `dispatch` from a handler. | [Background jobs](jobs.md#step-1--define-a-job) |
| Run jobs without a web server | `cargo run -- run-workers` runs the queue and the scheduler only. | [`run-workers`](jobs.md#run-workers-the-same-binary-no-http) |
| Keep a job's data secret in the database | Set `const PAYLOAD: PayloadCodec = PayloadCodec::Sealed` on the job. | [Sealed payloads](jobs.md#sealed-payloads-keep-a-jobs-data-secret) |
| Keep slow jobs away from fast ones | Give each tenant a second, named queue with its own number of workers. | [Named queues](jobs.md#named-queues) |
| Run at most N jobs at once, over all servers | Dispatch with a `JobLimit`, or cap a tenant with `per_tenant_cluster`. | [Limits over all processes](jobs.md#limits-over-all-processes) |
| Show whether a job is waiting, running, failed or done | `DatabaseJobQueue::states` gives a `JobState` for each job id. "Done" needs the run history. | [Where does my job stand?](jobs.md#where-does-my-job-stand) |
| See when a job started, when it finished and how long it took | Add `.run_history(RunHistory::new())` to the queue. The Jobs page then has a **History** tab, and `DatabaseJobQueue::runs` reads the same from code. | [Run history](jobs.md#run-history-when-did-it-run-and-how-long) |
| See when a schedule last ran | Open it in the admin and look at **Last runs**. | [When did it run?](schedules.md#when-did-it-run) |
| Retry, cancel or look at a job by hand | Open the admin's Jobs page, `/__jobs`. It needs the permission `rustango_jobs.view`. | [The Jobs page](jobs.md#the-jobs-page-in-the-admin) |
| Run something every hour | `Cli::scheduler` with `every(..)` for a fixed pause. For "07:00 on Monday", kept in the database, use the add-on `rustango-schedules`. | [Running the workers](jobs.md#running-the-workers-cli--production) · [Schedules](schedules.md) |
| Let only one server do a task | Take a `DistributedLock`: `acquire` waits for it, up to the time you say. | [Wait for a lock](caching.md#wait-for-a-lock) |
| Let only a few servers do a task | Take a permit from a `Semaphore`. | [Let only a few in](caching.md#let-only-a-few-in-semaphore) |
| Keep a slow result in memory on every server | `StampedCache` keeps it; `invalidate` makes every server load it again. | [Keep built values in memory](caching.md#keep-built-values-in-memory-stampedcache) |
| Try a transaction again after a deadlock | Wrap the block in `atomic_retry` with `RetryOptions::new(3)`. | [Run it again after a conflict](transactions.md#run-it-again-after-a-conflict) |
| Create a tenant from its name only | `create-tenant "Acme Corp"`, or `ProvisionRequest::named("Acme Corp")`. The slug comes from the name, the database goes on the default saved server. | [Create a tenant from its name](tenant-databases.md#7-create-a-tenant-from-its-name) |
| Run my own setup for each new tenant | Add `on_tenant_provisioned(\|ctx\| ..)` to `TenantPools`. `ctx.create_database(..)` makes one more database; a purge drops it. | [App setup](tenant-databases.md#9-app-setup-after-a-create) |
| Run a command for every tenant | Add `--all-tenants` to an app command. | [Custom subcommands](manage.md#custom-subcommands) |
| Push live updates to a browser | Make a `KeyedEventBus`, `subscribe` in an SSE or WebSocket handler and `send` from any other handler. | [Server-Sent Events and WebSockets](websockets.md) |
| Send a live event to browsers on every server | Use a `ClusterEventBus`: `table` on any database, `connect_postgres` for no delay on PostgreSQL. | [Across processes](websockets.md#across-processes) |
| Tell AI agents on every server that their tools changed | Call `Cli::mcp_events(McpEvents::new())`. | [MCP](mcp.md) |
| See where a slow request spends its time | Add the crate `rustango-telemetry` and call `rustango_telemetry::init()` first in `run()`, or start with `cargo rustango new --telemetry`. It sends traces and metrics to an OpenTelemetry collector. | [Telemetry](telemetry.md) |
| See which background job, cache call, mail or other service was slow | Nothing more than `rustango_telemetry::init()` for jobs, cache, files and mail. For a call to another service use `send`, for other work `task`. | [Telemetry](telemetry.md#jobs-cache-files-mail-and-sign-ins) |
| Test a view | Wrap your router in `TestClient` and send requests in process, with no server. | [Testing](testing.md#step-1--drive-your-app-with-testclient) |
| Change or turn off the error pages | Put `errors/404.html` in `templates/`, or set `[errors] enabled = false`. | [Error pages](html-views.md#error-pages) |
| Say where the database is | Set `DB_HOST`, `DB_USER`, `DB_PASSWORD` and `DB_NAME`, or one `DATABASE_URL`. | [Where the database is](database-tuning.md#where-the-database-is) |
| Give each CPU core its own part of the server | `[server] runtime = "per-core"`, with handlers that never block and a pool of at least 2 × (cores + 1). `"shared"` switches back. | [Switch and switch back](speed-tuning.md#switch-and-switch-back) |
| Make the app faster | Keep mimalloc on, size the pool to the database, and measure with `oha` before and after. | [Making Rustango fast on axum](speed-tuning.md) · [Database tuning](database-tuning.md) |
| Use the ORM from actix-web | Turn off default features, call `configure_pools` before `Pool::connect`, and share one `Pool` through `web::Data`. | [Rustango with actix-web](actix-web.md) |
| Deploy | Set `RUSTANGO_ENV=prod`, run `dbmigrate apply` and `check --deploy`, then build with `cargo build --release`. | [Getting started, Step 18](getting-started.md#step-18-deploy-to-production) · [Auditing before you deploy](security.md#auditing-before-you-deploy) · [Deploying on Kubernetes](deploying-kubernetes.md) |

## More recipes: the cookbook

The [cookbook](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/cookbook_blog/COOKBOOK.md)
is a runnable blog app with recipes for models, the ORM, migrations, the
admin, REST APIs, multi-tenancy and more. The recipes are backed by tests.
For multi-tenancy itself, start with [Multi-tenancy](tenancy.md).
