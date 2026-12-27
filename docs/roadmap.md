# Roadmap and feature status

This page says where Rustango is going, how complete each feature is today, and how it compares with Django, Laravel and Cot. The status table was checked against the code and the guides of the 0.95.0 release, and the rows that changed since then are updated up to 0.98.0. When a row and the code disagree, the code wins and the row is a bug you can report.

## Roadmap

The goal is to finish the work that has to happen before 1.0 and stabilise it, then ship 1.0.0 with the promise on the [stability page](stability.md). The dates are targets, not promises: a release can move, shrink or be split if a fix needs more time. 1.0.0 also waits for axum 0.9, which is not released yet.

| Release | Target date | Goal |
|---|---|---|
| 0.95.0 | Released 12 December 2026 | The big clean-up of the public API. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) lists each break and its fix. |
| 0.96.0 | Released 16 December 2026 | Migrations and jobs reliability, tenant database logins, shared single sign-on, the new admin look. |
| 0.97.0 | Released 18 December 2026 | Models defined at run time, one error format, permission sources, staff logins for the admin, sealed job payloads. |
| 0.98.0 | Released 21 December 2026 | Coordination between several servers, a Jobs page and job run history, schedules with cron expressions, many more ViewSet options, speed. |
| 0.99.0 | After 0.98.0 | The last release that is allowed to break the API. Your own error type in a transaction, wrong column names and negative limits refused, a rate limit per signed-in user, secure cookies by default, sorting and pickers in the admin, HTML error pages by default, a better deploy guide. |
| 1.0.0 | After 0.99.0, once axum 0.9 is out | axum 0.9 and the API freeze. |
| 1.1.0 | February 2027 (target) | Identity and access: 2FA recovery codes, ready-made sign-up and password reset pages, sign-in for the users of an app without tenants. |
| 1.2.0 | April 2027 (target) | Observability: metrics of the connection pool, spans for migrations and refused permissions, error tracking, dashboards. |
| 1.3.0 | June 2027 (target) | Jobs: chains and batches, a Redis queue, SMS and custom notification channels. |
| 1.4.0 | August 2027 (target) | ORM and data: reports (sums over an expression, group by date, reading joined rows), composite primary keys, full-text search on MySQL and SQLite, data migrations written in Rust. |
| 1.5.0 | October 2027 (target) | APIs: an OAuth2 authorization server and GraphQL. |
| 1.6.0 | December 2027 (target) | Operations and developer experience: an interactive shell, browser tests, a Helm chart, admin dashboards. |
| 1.7.0 | February 2028 (target) | Real time and front end: presence and private channels with a JavaScript client, template partials, `.po` files. |
| 2.0.0 | Second half of 2028 (target) | The next breaking release: defaults that 1.x cannot change, and the next majors of axum and sqlx. |

After 1.0.0 each 1.x release only adds: new behaviour is opt-in, and nothing you use breaks before 2.0.0. If 1.0.0 has to wait longer for axum, the 1.x dates move with it.

Until 1.0.0 a 0.x minor can break things, so pin a version you have tested.

## Feature status

Status values:

- **done**: works on the backends named in the note and is covered by a guide.
- **partial**: works, with a gap or a limit named in the note.
- **planned**: not built yet; the note says where it is planned.
- **not planned**: no plan for now.

| Area | Feature | Status | Note |
|---|---|---|---|
| ORM | Models, relations, filters, transactions, soft delete | done | PostgreSQL, MySQL 8 and SQLite from one model. See the [ORM guide](orm.md). |
| ORM | Aggregates, window functions, SQL functions | done | `sin`, `cos`, `tan` and `atan2` do not work on SQLite, as `sqrt` and `power`. |
| ORM | See the SQL of a query | done | `to_sql`, `to_compiled`, and `to_sql_with_binds` for logs. See [the SQL of a query](orm.md#see-the-sql-of-a-query). |
| ORM | Row locks | done | `select_for_update` and the shared `for_share`, with `skip_locked`, `nowait` and `of`. SQLite has no row locks. See [locking rows](orm.md#locking-rows-for-update). |
| ORM | Expression aggregates, group by date, join projections | planned | 1.4.0. |
| ORM | JSON columns | partial | A key path reads as text, a number or a bool on every backend. `json_contains` works on every backend; `json_contained_by` and the key tests not on SQLite. See [JSON](orm.md#json--jsonb). |
| Migrations | Engine v2 (`dbmigrate`) | done | Recommended. PostgreSQL 11+, SQLite and MySQL 8.0.16+. See [migrations v2](migrations-v2.md). |
| Migrations | Engine v1 (`makemigrations`, `migrate`) | done | Frozen: kept for MariaDB and for projects not yet switched; `dbmigrate adopt` moves a project to v2. |
| Multi-tenancy | Schema mode | done | PostgreSQL only; a login role per tenant. See [multi-tenancy](tenancy.md). |
| Multi-tenancy | Database mode | done | PostgreSQL, MySQL and SQLite; databases and logins made on a saved server (see [tenant databases](tenant-databases.md)). |
| Multi-tenancy | Schema aliases | done | A model can live in another schema or database; changing the rule for existing tenants is not supported (see [schema aliases](schema-aliases.md)). |
| Multi-tenancy | Tenant database logins | done | Each tenant's database can have its own login, with a password made from a secret. See [tenant databases](tenant-databases.md). |
| REST | ViewSets, serializers, pagination, filters | done | See [ViewSets](viewsets.md) and [serializers](serializers.md). |
| REST | One error format across the API | done | The built-in format, RFC 7807 or your own. |
| REST | GraphQL | planned | 1.5.0. |
| OpenAPI | Spec generated from ViewSets | done | Behind the `openapi` feature. See [OpenAPI](openapi.md). |
| Auth | Sessions, passwords, login throttling | done | See [sessions](auth-sessions.md) and [passwords](auth-passwords.md). |
| Auth | JWT: HS256, and RS256/ES256 with JWKS | done | The public-key forms are opt-in (`jwt-asym`, `jwt-jwks`). See [JWT](auth-jwt.md). |
| Auth | API keys and HMAC | done | See [API keys](auth-api-keys.md) and [HMAC](auth-hmac.md). |
| Auth | Passkeys (WebAuthn) and TOTP | done | Behind the `passkey` and `totp` features. See [security](security.md). |
| Auth | SSO with OIDC and built-in providers | done | See [SSO](sso.md). |
| Auth | Permission sources, shared SSO | done | Read permissions from your own tables; share one sign-in provider between tenants. See [SSO](sso.md). |
| Auth | 2FA recovery codes, ready-made sign-up and password reset pages | planned | 1.1.0. |
| Admin | Auto-admin, audit log, permissions | done | Operators of a multi-tenant app get an [operator console](operator-console.md). |
| Jobs | Queue (memory or database) and scheduler | done | The database queue runs on PostgreSQL, MySQL 8 and SQLite, with named queues, limits over all servers and a Jobs page in the admin. See [jobs](jobs.md). |
| Jobs | Schedules with cron expressions | done | From 0.98.0, in the add-on crate `rustango-schedules`. The built-in scheduler has fixed intervals only. See [schedules](schedules.md). |
| Jobs | Chains and batches, Redis queue | planned | 1.3.0. |
| Caching | In-memory, Redis and database backends | done | Redis is behind `cache-redis`. See [caching](caching.md). |
| Storage | Local disk, S3-compatible, Azure Blob | done | See [files](files.md). |
| Email | Console, SMTP and in-memory backends | done | SMTP is behind `email-smtp`. See [email](email.md). |
| Webhooks | Signature checks and queued delivery | done | Behind `webhook` and `webhook-delivery` (see [security](security.md#webhooks-from-webhook_delivery)). |
| Rate limiting | Per IP, user, API key or header | done | A shared limit across processes needs the Redis cache. See [middleware](middleware.md). |
| i18n | Catalogs, plurals, locale resolution | done | See [i18n](i18n.md). |
| Templates | Server-rendered views | done | Tera templates. See [HTML views](html-views.md). |
| Real time | WebSockets and SSE | done | See [WebSockets and SSE](websockets.md). |
| AI agents | Built-in MCP server | done | Behind the `mcp` feature. See [MCP](mcp.md). |
| Testing | Test client, factories, database helpers | done | Test client behind `admin` or `test-client`. See [testing](testing.md). |
| Deployment | Kubernetes guidance | done | [Deploying on Kubernetes](deploying-kubernetes.md): Job or boot migrate, probes, exit codes, PgBouncer and fleet rollouts, tested with real replicas on all three backends. Helm chart: planned (1.6.0). |
| Observability | Request spans, metrics, request ids | partial | The add-on crate `rustango-telemetry` sends spans of requests, queries and jobs, metrics and logs to an OpenTelemetry collector, and joins the traces of trusted callers. Error tracking: planned (1.2.0). See [telemetry](telemetry.md) and [logging](logging.md). |
| Databases | PostgreSQL | done | The default backend. |
| Databases | MySQL 8 | done | Engine v2 needs 8.0.16 or later. |
| Databases | SQLite | done | 3.35 or later, bundled. |
| Databases | MariaDB | partial | Runs on the MySQL driver with migrations engine v1 only; engine v2 refuses it. |
| Databases | MongoDB | planned | Low priority. |
| Models | Models defined at run time | done | The add-on crate `rustango-dynmodels`. See [runtime models](runtime-models.md). |

## Parity with other frameworks

The three tables below compare Rustango with the framework you may be choosing it over. They were checked in December 2026 against Django 6.1 (and the 5.2 LTS), Laravel 13.x and Cot 0.8.0. The other framework's column names its core or the well-known package most projects use, and says which one. Where the other framework is ahead, the row says so.

Status values for the comparison:

- **done**: built in today.
- **partial**: built in, with a gap named in the note.
- **planned (version)**: planned for the named release.
- **not planned**: no plan for now; the note says what to use instead.

## Django parity

| Feature | Django has | Rustango status | Note |
|---|---|---|---|
| Performance (same blog benchmark) | Django on gunicorn: 697 req/s uncached index, 11 012 cached; 224 MiB under load | done | Ahead: Rustango served 6 341 / 200 167 req/s at about 7 MiB in the same run (0.60.6), and 17 401 req/s uncached after the round 2 fixes. One laptop, read-heavy pages; see [benchmarks](benchmarks.md). |
| Model relations | ForeignKey, OneToOne, ManyToMany, generic relations | done | The same four, plus polymorphic many-to-many. See [models](models.md). |
| Composite primary keys | `CompositePrimaryKey` | planned (1.4.0) | Today: a surrogate key plus `unique_together`. |
| Queries and expressions | Q, F, Case, subqueries, union | done | Typed filters; in the strict flavour a wrong column does not compile. See the [ORM guide](orm.md). |
| Aggregates and GROUP BY | `aggregate`, `annotate`, conditional aggregates | partial | Aggregates, conditional aggregates and HAVING work. Expression aggregates and group by date: planned (1.4.0). |
| Window functions | `Window` expressions | done | On all three backends. |
| Raw SQL | `raw()`, `connection.cursor()` | done | A raw SQL escape hatch with bound parameters. |
| Avoiding N+1 queries | `select_related`, `prefetch_related`, fetch modes | done | The same two tools. A foreign key is never loaded behind your back, so there is no hidden lazy query. |
| Databases | PostgreSQL, MySQL, MariaDB, SQLite, Oracle | partial | PostgreSQL, MySQL 8 and SQLite from one model. MariaDB on the older migrations engine only. No Oracle (not planned). |
| Migrations: autodetect, rollback, squash | `makemigrations`, reverse migrations, `squashmigrations` | done | Diffs the models, like Django. A rollback is planned and its data checked before it runs. See [rollback](migrations-v2-rollback.md). |
| Zero-downtime migrations | Not in core (third-party packages) | done | Ahead: an expand/contract split, batched data steps that resume after a crash, tenant fleets. See [migrations v2](migrations-v2.md). |
| Admin | `django.contrib.admin` | done | Built from each model: inlines, actions, filters, search, autocomplete, audit log, TOTP and SSO sign-in. Fewer themes and add-ons than Django's admin. |
| Forms and generic views | Form, ModelForm, formsets, class-based views | done | Form, ModelForm, formsets, CSRF and List/Detail/Create/Update/Delete views. See [HTML views](html-views.md). |
| Sessions and users | `django.contrib.auth`, sessions | done | Plus a device list with revoke, login throttling and account lock. |
| Permissions | Model permissions and groups; object permissions via django-guardian | done | Roles, model permissions and object permissions built in. The role tables ship with the `tenancy` feature. |
| Password reset | Ready-made views and templates | partial | Signed reset, email verification and magic-link tokens. You write the routes and templates. See [auth flows](auth-flows.md). |
| Social login and SSO | django-allauth | done | OIDC and OAuth2 providers (Google, GitHub, Microsoft, Apple, GitLab, Discord, Facebook). See [SSO](sso.md). |
| Two-factor auth | django-allauth MFA, django-otp | partial | TOTP and passkeys. No recovery codes yet (planned, 1.1.0). |
| API tokens | DRF tokens, SimpleJWT | done | API keys, JWT (HS256, RS256, ES256 with JWKS) and HMAC. |
| REST framework | Django REST framework | done | ViewSets, serializers, filters, pagination, throttling, versioning, JSON:API. No browsable HTML API; Swagger UI covers exploring. |
| OpenAPI | drf-spectacular | done | Generated from ViewSets. See [OpenAPI](openapi.md). |
| GraphQL | Graphene, Strawberry | planned (1.5.0) | Use async-graphql with axum in the meantime. |
| Multi-tenancy | django-tenants (PostgreSQL schemas) | done | Ahead: schema per tenant on PostgreSQL or database per tenant on all three backends, with an operator console. See [multi-tenancy](tenancy.md). |
| Background jobs and scheduling | Tasks framework; Celery and Celery beat for workers and cron | partial | Memory and database queues with retries, delays, unique jobs and a dead-letter handler, a fixed-interval scheduler and a Jobs page in the admin. Cron expressions are in the add-on crate `rustango-schedules`. No chains or groups (planned, 1.3.0). |
| Caching | Per-view, fragment, low level; Redis, Memcached, database, file | done | Memory, Redis and database; per-page and fragment caching. No Memcached. |
| Storage | `FileSystemStorage`, django-storages | done | Local disk, S3-compatible and Azure Blob, plus a media library. |
| Email | SMTP, console, file and in-memory backends | done | The same four. See [email](email.md). |
| i18n | gettext `.po` files, `makemessages`, time zones | done | JSON catalogs with plurals, overrides editable at run time, time zones. No `.po` files. |
| Templates | Django templates, Jinja2, template partials | done | Tera. No helper to render a single block of a template. |
| Signals and events | Signals | done | Model signals and a typed event bus. |
| Testing | TestCase, test client, fixtures, Selenium live server | partial | Test client, rollback per test, factories, one suite on three backends. No browser driver. Browser tests: planned (1.6.0). |
| CLI | `manage.py`, `shell` | done | Manage verbs, `make:*` generators, `check --deploy`. No interactive shell. See [manage](manage.md). Interactive shell: planned (1.6.0). |
| Real time | Channels (package) | partial | WebSockets and SSE built in. The cross-process bus works on every database; no presence. |
| Compile-time checks | Errors show at run time | done | Ahead: models, queries and field names are checked by the compiler. |
| Ecosystem | Thousands of packages, about 20 years of use | partial | Far smaller. Any axum or tower crate works, but there are few packages made for this framework. |

## Laravel parity

| Feature | Laravel has | Rustango status | Note |
|---|---|---|---|
| Performance (same blog benchmark) | Octane: 1 098 req/s uncached index, 5 884 cached, 241 MiB; php-fpm: 518 / 3 326, 89 MiB | done | Ahead: Rustango served 6 341 / 200 167 req/s at about 7 MiB in the same run (0.60.6), and 17 401 req/s uncached after the round 2 fixes. See [benchmarks](benchmarks.md). |
| Model relations | Eloquent: one-to-one, one-to-many, many-to-many, polymorphic | done | Foreign keys, one-to-one, many-to-many, polymorphic many-to-many and generic relations. |
| Query builder | Fluent builder, subqueries, unions, raw expressions | done | Typed and checked at compile time in the strict flavour. |
| Window functions | Raw expressions only | done | Ahead: a typed API on all three backends. |
| Casts, scopes, soft delete | Casts, accessors, local and global scopes, `SoftDeletes` | done | Casts, query shortcuts, global scopes and soft delete (hidden from queries by default). |
| Eager loading | `with()`, `preventLazyLoading` | done | `select_related` and prefetch. Foreign keys never load lazily. |
| Full-text search | `whereFullText` (MySQL, PostgreSQL), Scout | partial | PostgreSQL only. MySQL and SQLite: planned (1.4.0). |
| Migrations | Hand-written up/down, rollback, `schema:dump`; no zero-downtime tooling in core | done | Ahead: generated from the models, rollback checked before it runs, squash, an expand/contract split and resumable batched data steps. |
| Admin panel | Nova (paid), Filament (third party) | done | Built in and generated from the models. No dashboard widgets or charts. |
| Validation | Validation rules, form requests | done | Field validators, forms and serializer validation. |
| Auth scaffolding | Starter kits and Fortify: login, sign-up, reset and verification pages | partial | Sessions, login throttling and signed reset, verification and magic-link tokens. Login pages ship for the admin and tenant consoles; sign-up and reset pages are yours to write. |
| Gates and policies | Gates, policies | done | Role permissions and object permissions, used the same way by the admin, ViewSets and HTML views. |
| Two-factor auth | Fortify: TOTP and recovery codes | partial | TOTP and passkeys. No recovery codes yet (planned, 1.1.0). |
| Social login | Socialite | done | OIDC and OAuth2 providers built in. |
| API tokens and SPA auth | Sanctum | done | API keys, JWT, HMAC and session cookies. |
| OAuth2 server | Passport | planned (1.5.0) | Only the client side today. |
| API resources | Eloquent API resources, JSON:API resources | done | Serializers and JSON:API. See [serializers](serializers.md). |
| OpenAPI | Packages such as Scramble | done | Generated from ViewSets. |
| Multi-tenancy | Packages; teams in the starter kits | done | Ahead: schema or database per tenant, built in. |
| Queues and dashboard | Redis, SQS, database and Beanstalkd drivers; chains and batches; Horizon | partial | Memory and database queues. No Redis or SQS driver, no chains or batches (planned, 1.3.0). A Jobs page in the admin shows waiting, running and dead jobs. |
| Task scheduling | Scheduler with cron expressions and `onOneServer` | partial | Fixed intervals in the core. Cron expressions, time zones and one start per period over all servers are in the add-on crate `rustango-schedules`. |
| Cache | File, Redis, Memcached, database, DynamoDB; atomic locks | done | Memory, Redis and database; distributed locks; feature flags like Pennant. |
| Storage | Local, S3, FTP, SFTP | done | Local disk, S3-compatible and Azure Blob. No FTP or SFTP. |
| Mail and notifications | Mailables; mail, database, broadcast, Slack and SMS channels | partial | Mail, database and Slack channels. No SMS or broadcast channel. |
| Broadcasting | Reverb, Echo, private and presence channels | partial | WebSockets, SSE and per-user events. No presence, no private-channel protocol, no JavaScript client. |
| Events and observers | Events, listeners, model observers | done | A typed event bus and model signals. |
| Front end | Blade, Livewire, Inertia starter kits | partial | Tera server-rendered views. No Livewire- or Inertia-style layer. |
| Testing | Pest, HTTP tests, fakes, Dusk browser tests | partial | Test client, an in-memory mailer, factories, one suite on three backends. No browser tests. Browser tests: planned (1.6.0). |
| CLI | Artisan, `make:*`, Tinker | done | Manage verbs and `make:*` generators. No REPL like Tinker. Interactive shell: planned (1.6.0). |
| Monitoring | Telescope, Pulse, Nightwatch | partial | A development debug panel, Prometheus metrics and request ids. OpenTelemetry export is in the add-on crate `rustango-telemetry`. No production dashboard: planned (1.2.0). |
| AI tooling | AI SDK, Boost (MCP) | partial | A built-in MCP server, aware of tenants. No LLM SDK (not planned: use a Rust crate). |
| Deployment | Forge, Vapor, Cloud, Octane | partial | One binary and a scaffolded Dockerfile. No hosting product (not planned). |
| Ecosystem | Large first-party and community package set | partial | Far smaller. |

## Cot parity

Cot is the closest Rust framework in shape: also batteries included, with an ORM, migrations and an admin. Both are young, 0.x and have small communities.

| Feature | Cot has | Rustango status | Note |
|---|---|---|---|
| Performance (same blog benchmark) | 2 018 req/s uncached index, 9 282 detail, 190 245 cached; 22.6 MiB | done | Ahead: Rustango (actix) served 17 401 / 27 292 / 231 975 req/s at 6.3 MiB in the same round. Cot ran more queries per page and a 10-connection pool (no setting for it). See [benchmarks](benchmarks.md). |
| Databases | SQLite, PostgreSQL, MySQL | done | The same three. MariaDB runs on the older migrations engine only. |
| Model relations | `ForeignKey` with `on_delete` and `on_update` | done | Foreign keys, one-to-one, many-to-many and generic relations. |
| Queries | Filters, ordering, pattern matching, expressions | done | Also aggregates, window functions, subqueries, CASE and unions. |
| Raw SQL | A raw SELECT escape hatch | done | Both have one. |
| Transactions | Transactions | done | Both have them. See [transactions](transactions.md). |
| Bulk writes and upsert | Bulk insert, insert-or-update | done | Bulk insert, update and delete, plus upsert. |
| Migrations: autodetect | Generated as Rust source files | done | Both generate migrations from the models. |
| Migrations: rollback | Rollback with a dry run | done | Rollback is planned and its data checked before it runs. |
| Migrations: squash and zero downtime | Custom operations | done | Ahead: squash, expand/contract split, resumable data steps, tenant fleets. |
| Admin | Built in; each model needs `AdminModel` and `Form` derives and a registration | done | Ahead: every model is in the admin without extra code; inlines, bulk actions, audit log. |
| Forms | `#[derive(Form)]`, CSRF | done | Both. |
| Templates | Askama, checked at compile time | done | Tera, loaded at run time. Cot is ahead here: a template typo is a compile error in Cot. |
| Sessions and login | Sessions (memory, database, file, Redis), database users | done | Sessions on memory or Redis, users, login throttling. |
| Permissions | Not in the guide | done | Ahead: roles, model and object permissions. |
| 2FA, SSO, JWT, API keys | Not in the guide | done | Ahead: TOTP, passkeys, OIDC, JWT, API keys, HMAC. |
| REST layer | JSON responses | done | Ahead: ViewSets, serializers, filters, pagination. |
| OpenAPI | Generated (aide) with Swagger UI | done | Both, with Swagger UI. |
| Cache | Memory, Redis | done | Memory, Redis and database. |
| Email | Console, SMTP | done | Console, SMTP, in-memory and file. |
| Static files | Built in | done | Both. Here with hashed names and SRI. |
| Multi-tenancy | None | done | Ahead. |
| Jobs and scheduling | None | done | Ahead: queues and a scheduler. |
| i18n | None | done | Ahead. |
| Real time | None | done | Ahead: WebSockets and SSE. |
| Testing | Test client, request builder, test database, fake data | done | Test client, factories, rollback per test, one suite on three backends. |
| CLI | `cot new`, migration commands, project commands | done | `cargo rustango new`, manage verbs, `make:*` generators. |
| Routing | Own router on hyper, URL reversing | done | axum routing with named URLs and `reverse`. See [URLs](urls.md). |
| Speed and memory | See the benchmark | done | Measured side by side on the [benchmarks page](benchmarks.md). |

## Contributing

Issues and feedback are welcome in the [GitHub repository](https://github.com/ujeenet/rustango/issues). A missing feature, a wrong row in the table above or a guide that does not match the code are all worth a report.
