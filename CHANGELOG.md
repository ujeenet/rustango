# Changelog

All notable changes to rustango. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project loosely follows [SemVer](https://semver.org/), but nothing before 1.0 has a stability guarantee.

## [Unreleased]

## [0.99.6] — 2027-01-01

### Added

- `[storage.disks.<name>] identity = "workload"` or `"managed"`, with an optional `client_id`: an Azure disk needs no account key.
- `MediaDecision::Unavailable`: a media policy that cannot decide answers `503`.
- `testkit`: test tables have the model's CHECK rules on all three databases.
- `testkit::matrix::is_mariadb(pool)` tells MariaDB from MySQL.
- The admin offers "restore" for files and folders of the media library in the trash.
- MCP: `update_skill` and the command `update-skill` change the texts and the tool list of a skill. `upsert_skill` also creates it when it is missing.
- `ViewSet::openapi_error_format(format)` names the error format your app answers in.
- Engine v2 data steps: `filter_gte`.
- `JwtBackend::from_session_secret` works without the `postgres` feature.

### Changed

- Dependencies: `redis` 1.8 and `rand` 0.10. Cache timeouts and retries stay as they were.
- `sum_over` and `avg_over` give the same value kind as `sum` and `avg` on every database: `I64`, `F64` or, for the sum of a decimal column, `Decimal`. See UPGRADING.
- `min_over`, `max_over`, `first_value`, `last_value`, `lag` and `lead` give the kind of their column on every database. SQLite gave a decimal as `F64` and a date as text, MySQL an `i32` as `I64`. See UPGRADING.
- URL checks (the `url` validator, `validate_url`, url form fields) refuse any space, line break or control character. Before, spaces around the URL and in the host were accepted.
- A filled `[mail]` section stops the start of an app built without the `email` feature. Before, it was ignored.
- `MediaPerms` refuses a credential of another tenant, or of none, on a tenant's route, as the other permission checks do.
- A JWKS key set is cached for 12 hours at most, not 24.
- `m2m_changed` inside an `atomic` block is sent after the commit. A rolled-back change sends none.
- `Media::objects()` and `MediaCollection::objects()` hide rows in the trash.
- The OpenAPI document gives the error answers of a ViewSet a schema. Before, they had only a text.
- `Model::sole(..)` reads two rows at most. Its `MultipleRowsReturned` error then says `count: 2`, as `QuerySet::sole` does, not the number of all matches.
- `ModelFormFor` leaves out superuser-only fields (`register_admin_superuser_fields!`) until `acting_superuser(true)`, as `ModelForm` does.

### Fixed

- Audit log: a `Decimal` field without a declared scale is logged only when its value changed. On MySQL, each save logged it with an old value padded to 28 places.
- Audit log: a decimal typed with more or fewer trailing zeros than the stored one is no change. Without a declared scale it is logged without trailing zeros.
- MySQL: a set operation inside another one, or with its own limit, works in `exists` and relation filters. Before, it failed with error 1222. MariaDB still refuses it.
- A foreign key named like its model's own table works in `select_related`, lookups, `order_by` and the admin list. Before, the database refused the query.
- `Jwks` and SSO: when the key set cannot be refreshed, the last good one stays in use, up to 24 hours after it was fetched. Before, every token was refused.
- `MediaPerms` answers `503`, not `403`, when the permissions cannot be read.
- `IdempotencyLayer` does not store a response when an outer `SessionLayer` starts, rotates or ends the session. Before, a retried login got `200` without a cookie.
- Engine v2: a library's migrations run on a project that made the library's tables on engine v1, also when they are of an older or newer release.
- SQLite: `run_ddl_idempotent` runs a script again that has no `IF NOT EXISTS`. Before, the second run failed.
- Deleting a file in the admin moves it to the trash, and `purge_orphans` removes the stored file. Before, the row was gone and the file stayed.

## [0.99.5] — 2026-12-31

### Added

- `[server] runtime = "shared"` or `"per-core"` switches the server mode in the settings file. `RUSTANGO_SERVE_RUNTIME` wins over it.
- `[server] max_connections`, `header_read_timeout_secs` and `keep_alive_timeout_secs`. Their environment variables win over them.
- `[server] compression_level` (1 to 9) compresses the answers of your own routes. Unset compresses nothing.
- Per-core mode logs one warning at start when the database pool is too small to split, with the size to set. `check --deploy` reports it too.
- New projects show the new `[server]` keys as comments; an api project shows the environment variables.

### Changed

- Server: a connection keeps one copy of the app. Before, each request made its own.
- `CompressionLayer` boxes a future only for an answer it compresses.
- `CompressionLayer`: an answer of known size below `min_size_bytes` is sent on without reading it first.
- `sanitize_filename` turns `.` and `..` into `_` and `__`.

### Fixed

- `testkit`: `TestClient` and `RequestFactory` panic when a request body cannot be built. Before, they sent an empty one.
- `testkit`: `with_overridden` sends the second `setting_changed` signal also when the test panics.
- `testkit`: `ScratchDb` reads an admin URL with a `/` in its query and keeps the query. `ScratchDb::owns_login` drops a login with the database.
- `CompressionLayer`: `gzip;Q=0` with a capital Q refuses gzip, as `q=0` does.
- Server: a connection timeout of many years in an environment variable is cut to one year. Before, it could make every connection fail.
- Server: up to 4,096 clients can wait to be accepted, not 128. When many connected at once, some were turned away and waited a second.
- Server: a connection that had just answered many requests at once could miss the stop signal and hold the shutdown up to its deadline.
- After sign-in, a page whose path only begins like the login or logout page, such as `/admin/login_attempts`, is no longer skipped.
- Postgres: a comment with a `\` is stored as written when `standard_conforming_strings` is off.
- `http2` feature: requests over HTTP/2 have a `Host` header. Before, the CSRF check refused forms sent over HTTP/2, and links built from the request had no host.
- Outbound calls also refuse `5f00::/16`, `2001::/23`, `100::/63` and `192.88.99.0/24`, which are not public. The allow list can let them in.
- CSRF: `Forwarded: Proto=https` counts as HTTPS in any letter case.
- `escapejs` also escapes `$` and `{`, so its output is safe in JavaScript template strings.
- Webhook signatures in hex are read strictly: digits only.
- `CsvResponse` sends its download header for a non-ASCII file name too, and replaces characters that disguise the extension with `_`.
- CSV exports also defuse a cell that starts with a line feed or a wide `＝`, `＋`, `－` or `＠`.
- `parse_cookie_header` keeps the first value of a repeated cookie name, as `cookie_value` does. Before, it kept the last.
- `TotpSecret::from_base32` refuses letters outside ASCII. Before, it read some of them, such as `Ł`, as another letter.
- Static files: a `Range` header with a `+` before a number is ignored, as other malformed ones are.
- Tenant admin: the sign-in, two-factor, change-password and set-password forms read at most 64 KiB and answer `413` above it. Before, they had no limit of their own.
- Admin SSO and MCP: the return address uses `X-Forwarded-Host` from a trusted proxy, and `http` on a loopback host, as member sign-in does. Behind a proxy that changes `Host`, check the address registered at your identity provider.
- SSO: a public host always gets `https` unless a trusted proxy says otherwise. A request with no host is refused; before, member sign-in used `localhost`.
- `reseal-tenant-secrets` skips only a table that is missing. Before, on PostgreSQL, other errors such as a missing column were skipped without a word.
- A wrong two-factor code in the tenant admin, the JSON login and the admin's SSO sign-in is written to the audit log.
- Admin: asking for the two-factor code no longer sends the `user_login_failed` signal.
- `ListView`: a yes/no filter also reads `yes` and `no`, as the REST API does.
- `Authorization: Basic` is read in any letter case.
- Operator console: after sign-in, `next=/logout` goes to the home page.
- `IdempotencyLayer`: the key uses the `Host` header before the HTTP/2 authority, as the rest of the app does.
- Static files: `If-Modified-Since` in the two older HTTP date forms is read too.
- Every yes/no environment variable reads `1`, `true`, `yes` and `on`, in any letter case.
- Forms and the REST API read a date-time with a space instead of `T`, or with a fraction of a second, in the same way.
- `inspectdb` and the generators escape a column or field named `gen`.
- Password reset and the other account flows answer `503` when the database is locked by another writer, not `500`.
- Purge: a tenant whose PostgreSQL URL names no database is checked by its user name, the database it really uses. Before, a database shared with another tenant could be dropped.
- `remove-db-server` and the console look at the `url_template` too. Before, a tenant that uses it blocked the removal of every server.
- Purge: a tenant whose database URL comes from `url_template` counts as a user of that database. Before, purging another tenant with the same SQLite file or MySQL database dropped it.
- Data migration steps: `update` and `delete` respect `limit(n)`. Before, they changed every matching row.
- `make:views`: the edit form keeps a stored `false` in an `Option<bool>` and a choice that is no longer listed. Run `make:views` again to get the new form.
- `UpdateView`: an unticked checkbox saves `false` in an `Option<bool>` too. Before, it saved `NULL`.
- Schema aliases: a new tenant can no longer take a database name that belongs to a tenant from `url_template`. Before, its first run could use that tenant's database.
- Purge: a tenant whose PostgreSQL URL names no database keeps that database safe also when it cannot sign in at the moment.
- A tenant suspended on another server is never put back into the tenant cache by a lookup that was already running.
- Tenant webhook: a slug that no hostname can hold (over 63 characters, or a hyphen at either end) is refused at once. Before, it was accepted and the run failed later.
- Tenant webhook: an empty `host_pattern` or `display_name` counts as not sent.
- `run-server --apex` counts everywhere the apex domain is read, such as the check that no tenant takes the apex host.
- A failed create on a saved server drops its new database also while a session is still open in it. If that fails, the run and the error say what is left.
- `ensure-tenant-roles --adopt` waits 30 seconds before it drops the old login, also when it goes on after a stopped run. Before, other servers could lose their login.
- Content type ids are read again after another server created or purged a tenant.
- A saved server is found as a tenant's admin when the URL writes its host as `[::1]` or with a dot at the end.
- A server is not removed while a tenant of an old, unlinked database record lives.
- `POSTGRES://`, `PostgreSQL://` and `MySQL://` are read like the lowercase schemes in every place.
- Two edits of one tenant at the same time can no longer leave it without a host, a path prefix and a port.
- A create, resume or purge from the console keeps the migration lock timeout its caller set, and runs on the main runtime in per-core mode.
- After a registry outage, the check for tenants in maintenance runs once, not once for each missed turn.
- `migrate-tenant-storage` is recorded as a run. A purge, password change or setup can no longer start in the middle of a move, nor a move in the middle of them.
- `migrate-tenant-storage` stops when the tenant was switched off or on meanwhile. Before, it could switch a suspended tenant on again.
- `migrate-tenant-storage`: the run's step that moves the data ends as done or failed. Before, it stayed started.
- Purge reads the tenant again after it opens its run, so a tenant moved meanwhile is not purged at its old place.
- Operator console: a purge started there is written to the audit log when it fails too.
- A tenant's base host can no longer be the apex domain. A tenant that already has it can still be edited.
- Operator names follow one rule in the console and the CLI: trimmed, not empty, not too long, not taken.
- `seed-permissions` and `sso-check` report a tenant row they cannot read and fail. Before, they skipped it.
- MySQL: a database made by a tenant setup hook gets the same collation as the tenant's own.
- A tenant whose migration failed is kept offline on every server, also with `boot = "off"`.
- `RegisteredHostResolver` sees a tenant changed on another server.
- A model with a sealed field and no key stops every server and worker at start, not only the multi-tenant server.
- `AppBuilder` in production refuses a sign-in lockout that is not shared between servers, as `runserver` does.
- PostgreSQL: `__in` and `__between` on a case-insensitive column over a relation ignore case, as `=` does.
- A sum, average, minimum or maximum over many-to-many links reads a link table with `schema = "..."` in its schema.
- `values_list` works after a union of queries that use `select_related`.
- `values` and `values_list` keep a `select_related` join that an order or another join still reads. Before, the query failed.
- `QuerySet::paginate` keeps a `limit` or `offset` set before it: `limit(100)` with pages of 20 ends after page 5. Before, it replaced them.
- Relation filters and counts: a join inside the filter may have the name of the outer table, such as a table `author` and a field `Book.author`. Before, every row matched, also in an update or a delete.
- `where_has_filter` and `where_doesnt_have_filter` with a union look at the row's own children in every part of it. Before, only in the first.
- `annotate_count_children_on` leaves out soft-deleted children, as `annotate_count` does.
- An `order_by` before `aggregate`, `annotate` or `values().annotate` sorts the result. One the result has no column for is refused; before, both were dropped without a word.
- SQLite: `repeat(text, 0)` gives an empty text. Before, it gave the text once.
- An audited `upsert` of a model with a `default_uuid_v7` key works, and the struct gets the key of the stored row.
- Runtime models with an audit log: a delete, soft delete or restore by schema is written to it.
- Fixtures: a row without its `default_uuid_v7`, `auto_now` or `auto_now_add` value gets one, as `insert` does.
- Jobs: a worker that waits for a database connection keeps its job, also with a short `reclaim_stuck_after`.
- The test and console mailers refuse a custom header that the SMTP mailer refuses.
- A time zone offset such as `+0599` is refused, as `+05:99` is.
- Derive: an unknown index method, an index with no column, and a `generic_fk` or `fk_composite` on a column the model does not have are compile errors.
- `#[data_step]`: a `down` that is not `async` is a compile error. Before, it was left out without a word.
- `dbmigrate` reads `--flag=value` like `--flag value`. Before, a single-database `down --database=reports` rolled back the main database.
- Migrations v2: a file that creates a table and adds a required column to it in a later step applies, squashes and rolls back. Before, it was refused.
- `dbmigrate apply --resume-forward --plan` only prints the plan. Before, it ran the half rolled back migration.
- `dbmigrate down` in a tenancy project with a separate migrator login keeps the tenant login's rights on tables it renames or makes again (MySQL).
- `dbmigrate down` stops on SIGTERM or Ctrl-C while it restores the rows of a data step without batches.
- `dbmigrate make --merge` works in an app whose files name a configured database.
- Migrations v2: a generated column can be added to a table with rows without a `--fill`. A `--fill` for it is refused, and an archive of it is not made: a rollback computes the values again.
- `dbmigrate apply` in a tenancy project takes `--tenant <slug>`, `--registry`, `--accept-drift`, `--accept-step-change`, `--accept-archive-size`, `--accept-failover` and `--resume-forward`. Before, the errors named flags the command did not know.
- `dbmigrate apply --plan` in a tenancy project makes the same checks as `apply`, and counts the registry's own new files.
- `dbmigrate check --drift` also compares the tables that exist in every database, and lists temporary defaults in a tenancy project too.
- `dbmigrate check` in a tenancy project no longer warns that applied tenant files are pending, and files of a configured database are looked up there.
- `dbmigrate apply --tenant` or `--registry` keeps an unfinished `down` of all tenants open. Before, the same `down` run again took the finished tenants back one more step.
- `dbmigrate apply --accept-step-change` works when the changed step belongs to a configured database.
- Migrations v2: a file that asked for an archive of a generated column still loads.
- `dbmigrate check` in a tenancy project warns about tenant files that no tenant has yet.
- Tenancy: warnings of a migration are printed with the database's name, and logged at boot.
- `migrate::v2::testing::at` tests data steps of registry, every-database and configured-database files.
- Password changes and resets, and operator changes from the command line, are written to the audit log.
- `change-password` and `change-operator-password` refuse a new password equal to the current one.
- `prune` and `flush` refuse a table, app or model name that does not exist.
- Generators see `tenancy` in a multi-line or renamed dependency, and `make:api_routes` picks the tenant form by itself. `--no-tenant` turns that off.
- `make:worker` is refused in a tenancy project, where it would read a queue no tenant uses. Use `run-workers`.
- A blank `RUSTANGO_BIND` or `RUSTANGO_APEX_DOMAIN` counts as not set.
- `check --deploy` sees every loopback address, ignores `[server] bind` when `RUSTANGO_BIND` is set, and warns about a database that is not PostgreSQL only in a tenancy project.
- `startapp` in a tenancy project prints the same report as in others.
- `cargo rustango new` offers MariaDB in its menu.
- MySQL: a unique key with the same name as a foreign key is read as its own. Before, drift checks could mix them up.
- `UpdateView`: a field sent back as the form showed it keeps its stored value. Before, a save cut a date and time to whole seconds, turned an empty text into NULL and changed line breaks.
- `ListView`: `filter_fields`, `search_fields` and `ordering_fields` accept a SQL column name, as documented. Before, such a filter was ignored and every row was listed.
- `UpdateView` saves a row whose required JSON or list field is empty. Before, it said that the field is required.
- `CreateView` stores text with LF line breaks and counts a line break once, as `UpdateView` does.
- `make:views`: the edit form shows a short text with line breaks in a text area. Run `make:views` again to get the new form.
- `UpdateView`: a save with nothing changed goes to the success page. Edited text is stored with LF line breaks.
- `CreateView`, `UpdateView` and `DeleteView` refuse to mount on the tenant tables `rustango_orgs` and `rustango_org_hosts`. They cannot check that a host is free.
- Translations editor: a save writes only the cells you changed. Before, it could undo what another person saved meanwhile.
- Translations editor: a value with line breaks keeps them, and a form over 1 MiB is saved up to the app's own body limit. Before, a larger form was lost.
- `SessionStore`: a user's session list lives as long as the sessions in use. Before, `sessions_of` and `revoke` could miss one after its first lifetime.
- `oauth2_router`: over HTTPS the flow cookie is named `__Host-rustango_oauth_flow`, and a flow signs in once per process.
- SSO: an ID token with a fractional `exp` or `nbf` is accepted, and one whose `nbf` is not a number is refused.
- CSRF: an empty cookie is replaced with a new token. Before, every form failed until the cookie was deleted.
- Admin SSO: the two-factor form accepts the origins in `trusted_origins`.
- `EtagLayer`: a 304 keeps every line of a repeated header such as `Vary`.
- `CspNonceLayer`: the nonce is written into every policy header, not only the first.
- `CompressionLayer`: `no-transform` on a second `Cache-Control` line counts too.
- `Vary` keeps the names of all its lines when a layer adds one.
- `Accept`, `Accept-Language` and `Accept-Encoding` read a `q=` weight in the same way.
- `PageKey::locale` lets `CachePageLayer::invalidate` delete the stored page of one language at once.
- `FileCache`: `set_forever` entries are not evicted while they fit their own caps, as in `InMemoryCache`.
- `InMemoryCache`: `incr` without a lifetime keeps a `set_forever` entry safe from eviction.
- `get_or_set` computes the value again when the stored one does not fit the type. Before, it failed until the entry expired.
- Admin: a new inline row gets its read-only time, as on the row's own page. Before, the save was refused.
- Admin: Delete on a row's page follows the delete right, and Edit the change right.
- Admin: before one row of a runtime table is deleted, the question names the rows that go with it.
- Admin list: "Clear all" stays in the trash view, and with an action chosen in both bars the bar you pressed wins.
- Admin: a linked row named by a number, a date or a yes/no field shows that name in lists and suggestions.
- Admin: a slug filled in as you type is the one `slugify` makes, also for letters such as `ß` and `ø`. The same goes for the new-tenant page.
- "Warehouse" page: your own imports stay in the list when other people import many files.
- `slugify_unicode` keeps combining marks, so Hindi or Thai words are not split.
- Audit log: a page past the end shows the last page.
- Admin date filter: a day the month does not have, such as 31 February, is ignored.
- Operator console: a logo or favicon up to the brand limit is accepted. Before, a form over 2 MiB answered "no file chosen".
- Page links: a `?` inside a query value is kept.
- MCP: with `allowed_origins`, a browser can read the 429 and 413 answers and the `Retry-After` and `WWW-Authenticate` headers. Preflight requests no longer count against the rate limit.
- MCP: the protected-resource document names the issuer, as RFC 9728 asks, not the address of its metadata.
- ViewSet OpenAPI: request bodies state the serializer's length and number limits, or the column's where they are stricter.
- Media: moving or tagging a file that is missing or deleted answers `404`.
- `HttpClient` honours a `Retry-After` given as a date.
- Flat pages: a path with spaces or non-ASCII letters is found.
- `reseal-jobs` and `reseal-tenant-secrets` also re-encrypt the queued jobs of switched-off tenants. Before, those jobs were lost once the old key was unset.
- `check --deploy` in a tenancy project says to run `reseal-tenant-secrets --apply` before `RUSTANGO_SECRET_KEY_PREVIOUS` is unset, not only `reseal-jobs`.
- Built-in commands no longer take the next flag as a value: `create-admin ann --password --superuser` is refused. Write `--password=--x` for a value that starts with `--`.
- `create-tenant`, `drop-tenant` and the other tenant commands take `--flag=value` everywhere, and `--help` prints the usage of each.
- A mistyped flag with a value, such as `--pasword=x`, is refused without printing the value.
- The menu asks for every missing name instead of ending with a usage error.
- The wizard no longer shows a password while you type it, and asks again when the two entries differ. It keeps the spaces around a password, piped ones too.
- `create_operator_if_missing` and `create_user_if_missing` give the same account for a name with spaces around it and when two processes run them at once.
- A lost database during `prune`, `clear-cache`, `createeventstable` or `create-admin` exits with code 1, so a Job tries again. Before it was 65.
- `ensure-tenant-roles` goes on past a tenant that fails, then names every failed one and exits non-zero.
- `ensure-tenant-roles --check` no longer stops at a tenant without a database URL.
- `list-roles` is in name order.
- `--help` in a tenancy project lists every command it runs.
- First-admin links state their real validity, minutes too.
- SSO and `oauth2_router`: a sign-in that fails because the identity provider is away no longer counts as a failed try. Before, users could still get `429` after it was back.
- `oauth2_router`: a callback with a wrong state or an expired flow counts as a failed try, as in the built-in SSO sign-ins.
- SSO: a callback answered with `429` works when it is loaded again later, for members, on the central host and on the way back from it.
- SSO: a database that fails during the sign-in no longer says that the account may not sign in.
- SSO: an error the identity provider sends back, such as `invalid_scope`, is written to the log at every sign-in page.
- SSO through a central host or with a one-time code no longer deletes old used ids on every sign-in.
- SSO `role_map`: a role in a list that has a comma in its name is refused. Before, it was read as two roles.
- SSO: a role name in an invite that is too long for any role is written to the audit log as unknown. Before, the invite's whole list was dropped without a word.
- Single-use password reset: a busy server or a failed database no longer uses up the link.
- `confirm_password_reset_into` and its single-use form return `Expired` when the user is gone. Before, they said OK.
- Single-use links: the used mark lasts five minutes longer than the link, so a server with a slow clock refuses it too. An in-memory cache is named in the log.
- MCP: the token endpoints refuse a user key whose owner is switched off or deleted.
- MCP: `create_skill` and `create_user_key` save everything or nothing, and a tool named twice is added once.
- MCP: `completion/complete` also suggests the static resources.
- `create_agent` and the console's new-operator form say that a name is taken also when another request took it at the same moment.
- MySQL: a permission denied to a user while another request grants it is stored. Before, it could be dropped without an error.
- `ensure-tenant-roles --rotate` can be run again on MySQL 8.0.14+: servers still on the previous secret keep their connections. Before, a second run dropped the old password.
- `ensure-tenant-roles --rotate-generation` is refused while `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` is set. Before, it cut off servers still on that secret.
- Registry admin: "New tenant" asks the app's `add` permission hook on `rustango_orgs`, as the admin's own add form does.
- A tenant that failed at first and was then resumed can be switched off and on again.
- `prune_runs` keeps every failed run of a tenant that still exists. Before, pruning let a half-made tenant be switched on.
- A failed read of `rustango_org_hosts` answers 503 on extra tenant hosts, not 404.
- A server you build by hand answers 503 for a tenant whose migrations failed, also when another process ran them.
- Live events and the check for tenants in maintenance go on after a database that stopped answering is back.
- Operator console: resetting an operator without a two-factor device, and testing a tenant's connection, are in the audit log.
- Operator console: a logo sent for a tenant that was purged meanwhile is refused, not stored.
- MySQL: a path prefix or `X-Org` header in another letter case finds no tenant, as on the other databases.
- MCP: an open stream ends within about a minute after its tenant moved to another database, so the client connects again.
- PostgreSQL frees the lock of an index build or a tenant login change about a minute after the machine holding it is lost.
- `IdempotencyLayer`: one short cache error during a slow request no longer lets a retry run the handler a second time.
- Feature flags: when the cache cannot be read, the flag is off. Before, a failed read could turn on a flag that was switched off.
- `CsrfLayer`, `MethodOverrideLayer`, `HmacAuthLayer` and `SessionLayer` work over a service with a concurrency limit or a buffer. Before, a request could panic.
- `MethodOverrideLayer`: a form field without `=` no longer hides `_method`. A refused body gets an error answer, not an empty one, and `413` also when an outer limit stopped it.
- `HmacAuthLayer`: a request body that breaks off gets `400`, not `413`.
- `SessionLayer`: signing out also removes a cookie named `__Host-` or set with `SameSite=None`.
- `CacheRateLimitLayer`: a window with a part of a second is rounded up. Before, it was cut, and the limit was looser.
- `FileCache`: counters start the clean-up too. Before, a rate limiter could fill the directory.
- `DatabaseCache`: `add` does not take a key at the very moment it expires, and on MySQL taking an expired key counts towards the clean-up.
- `CacheScope::global(..).app()`: `delete_prefix` refuses a prefix that covers every tenant's keys, as `clear` does.
- Locks and semaphores: a release that is cut off is finished in the background. Before, the lock stayed until its time ran out.
- Jobs: a job whose follow-up `enqueue` meets a busy or lost database is tried again. Before, it went to the dead letters at once.
- Jobs: a dead-letter callback, an SSO sign-up hook or an SSO signal receiver that panics at once no longer stops the worker or the sign-in.
- Jobs: the in-memory queue does not write the error text of a sealed job to the log.
- `[jobs] concurrency = 0` starts one worker and logs a warning. Before, no job ever ran.
- `check --deploy` warns when `[auth] lockout_duration_secs` is 0, as no account ever locks then.
- Flash messages: with an empty secret no message is read back, as anyone could forge one.
- MCP: too many open streams answer `429` with `Retry-After`, in the error format of the app.
- Webhook, Slack and JWKS errors say why the connection failed.
- Live events: a clean-up of old events that fails no longer makes every client load everything again.
- Live reload: the documented setup no longer reloads the page for ever. Compressed, partial and very large pages are sent unchanged.
- `DebugPanelState::default()` keeps 100 requests, as `new()` does.
- PostgreSQL: a `distinct_on` query inside a subquery keeps its order, so the right row of each group is taken. Before, it could be any row.
- PostgreSQL: `distinct_on` works on a column that a joined table has too, when the result leaves that column out. Before, the query failed.
- PostgreSQL: `lpad`, `rpad`, `repeat`, `substr`, `round_to` and `make_interval` take `i64` numbers and columns. Before, the query failed.
- PostgreSQL: `log_with_base` takes floats. Before, the query failed.
- PostgreSQL: a condition inside `CASE WHEN` and `is_distinct_from` treat a column as a plain filter does: case-insensitive text, ranges, and `like` on a number.
- PostgreSQL: a `CASE` in an update can write NULL, a range or an empty array to a column of any type. Before, the update failed.
- PostgreSQL: an empty array works in `array_contains`, `array_contained_by` and `array_overlap`, and in a save after a row whose array was not empty. Before, both failed.
- PostgreSQL: `values()`, `values_list()` and `raw_query_rows` read ranges, hstore, vectors and points, and arrays with a NULL in them. Before, `values()` gave NULL and the raw read failed.
- SQLite: `sign` of NULL is NULL. Before, it was 0.
- MySQL: `position(..)` and `json_array_length(..)` divided by a whole number give a whole number, as on the other databases.
- SQLite: a `Decimal` divided by a whole number keeps its fraction: 7.00 / 2 is 3.5. Before, it was 3, also when an update saved it.
- SQLite: `cast` to a whole number rounds, as on the other databases: 3.7 is 4. Before, it was 3, also when an update saved it.
- SQLite: `cast` of a `DateTime` to `Date` or `Time` gives the day or the time. Before, it gave the whole text, which matched nothing.
- PostgreSQL: `cast` of a `DateTime` to `Date` or `Time` counts in UTC, not in the zone of the session.
- SQLite: `round_to` with negative places rounds to tens and hundreds. Before, it rounded to a whole number.
- MySQL: `position` minds upper and lower case, and accents.
- PostgreSQL: `eq_expr` and its kin with a plain value treat a column as a plain filter does: case-insensitive text and ranges.
- PostgreSQL: `values()` and `raw_query_rows` read arrays of bool, uuid, float, decimal and date values, such as `array_agg` gives. Before, `values()` gave NULL and the raw read failed.
- `where_has`, `where_doesnt_have`, `where_has_count` and `annotate_count` over a many-to-many leave out targets that a soft delete or a global scope hides.
- `order_by` across a relation after a `union` is refused with a clear error. Before, the database refused the query.
- MySQL and SQLite: a column default with a PostgreSQL cast of more than one word, such as `'x'::character varying`, loses the cast. Before, `CREATE TABLE` failed.
- Sign-in: an account whose stored password hash cannot be read gets the same answer as a wrong password, and the cause is in the log. Before, some sign-in pages answered with an error.
- Change password, in the pages and in the commands, accepts every password hash that sign-in accepts, such as PBKDF2 or bcrypt.
- Account lockout: when the cache does not store a lock, the failed sign-ins stay counted and the error is logged. Before, the account got a new set of tries.
- A locked sign-in's `Retry-After` is the time the lock has left, not its full length.
- Failed API keys have their own limit per IP address. Before, a program with a dead key could lock out the people who share its address.
- Admin: wrong two-factor codes at sign-in no longer count as wrong passwords, and a wrong code when setting up a new device is written to the audit log.
- `CodeOwed::verify` writes a wrong code to the audit log.
- Admin SSO and operator console: a logout also ends a sign-in that still waits for its two-factor code.
- Admin: the session and the sign-in signal carry the username as it is stored, not as it was typed.
- Tenant admin: a message on a page is bound to its tenant. Before, a link with a message from one tenant showed it on another.
- Tenant admin: sign-in goes back to the page you asked for with its query, such as `?page=2`. After a form sent while signed out it goes to the start page, not to an address that answers `405`.
- Tenant admin: a sign-in or code form left open too long is shown again with a message, not as a bare `403`.
- `user_logged_out` carries the username for tenant admins and operators, and all auth signals carry the path the client asked for.
- A `401` from the JSON sign-in, the route gates, the `Principal` extractor, the media routes, HMAC and the agent token has a `WWW-Authenticate` header.
- Operator console: a form address opened as a page, and a sign-in after a form, go to the page the form is on.
- Operator console: "Test connection" says why a new tenant's database or name cannot be used.
- Operator console: the hosts page answers with an error, not `404`, when the registry cannot be read.
- Operator console: pages fit the width of a phone.
- `SessionUser` and `SessionOperator` log an error when the database cannot be read. The visitor still counts as signed out.
- Generated passwords use every allowed character equally often.
- Azure: a link to a file that a browser would run, such as `.xht` or `.shtml`, downloads it. Before, only some of these types did.
- Azure: links of 7 days share one signing key. Before, each link asked Azure for a new one.
- Azure: `create_container` returns an error for a container that is still being deleted. Before, it said the container exists.
- S3 and Azure: an empty file can be saved on servers that need a `Content-Length`.
- S3: a disk with only one of `access_key_id` and `secret_access_key` is refused at start.
- Media: Word, Excel and PowerPoint files keep their type. Before, they were stored as unknown data.
- Media: deleting a deleted file again keeps the first delete time, so the clean-up is not put off.
- `[audit] redact_paths` also hides path parts in the lines of failed request transactions and of CSP reports.
- `Debug` of the token request and answer types, `DbTarget` and `DatabaseUrlBuilder` hides passwords and tokens. A `pass=` in a Redis address is hidden too.
- The refusals of the allowed hosts, the HTTPS redirect and an unreadable upload form follow the app's error format.
- A `413` has the same message everywhere, and names the limit when it is known.
- Sign-in, the tenant admin and the operator console answer `503` with `Retry-After` when the database cannot be read.
- Tenant pages answer `HEAD`, and a `405` has an `Allow` header.
- MCP: a busy database is logged once, not also as an error.
- Translations: a second folder in `[i18n] locale_paths` adds to a language. Before, it replaced the whole language.
- `pgettext` uses the text without a context in the reader's language before the text of another language.
- Tenancy: a wrong setting stops the start before migrations and seeds run.
- Tenancy: static files of the app get the CORS and compression settings.
- Tenant admin: a custom view can read the mailer, the request id and the stop signal, and can upgrade to a WebSocket.
- Stopping the server or the workers waits until the locks of stopped jobs are given back.
- `run-workers` warns about caches that count in one process only, as the server does.
- An environment variable with a blank value counts as not set for `RUST_LOG`, `RUSTANGO_PROBE_ADDR`, the tenant login secrets and the impersonation time.
- `check --deploy` names a missing tenant login secret, and a `[database] backend` that is not the database in use.
- `check --settings` marks database parts that the environment replaces, shows `RUST_LOG`, and says correctly who reads `[cache]`, `[mail]` and `[admin]`.
- Commands and the operator console use the settings the app changed in code.
- The start warning about settings that do nothing also names `[server] trusted_proxies` and `[routes] account_totp_url`.
- New projects: the example environment file and the Dockerfile name `RUSTANGO_TENANT_ROLE_SECRET`.
- Runtime tables: a write that sets the soft-delete mark returns the row. Before, the row was saved and the write answered with an error.
- Runtime tables: a change to a table keeps a label that was set while the change ran.
- Runtime tables: a table that a newer version of the app points at cannot be dropped or renamed by an older one.
- Runtime tables: a formula that ends after `round(` or another function's `(` gets an error message. Before, the request panicked.
- SQLite: an insert into a column that was dropped meanwhile reports a changed table.
- SQLite: the first connection to a new database file no longer fails now and then with "database is locked".
- Table and schedule pages: a busy or lost database answers `503` with `Retry-After`, not `500`. The REST API does so for the links of a runtime table too.
- Table and schedule pages: Enter in a text field saves the form, or looks at the file again. Before, it pressed the first button of the form.
- Table import: the upload time says it is UTC, and file sizes are rounded.
- Admin staff: giving the same role or permission twice at the same moment is no error.
- Telemetry: spans name the table of every framework query, not only of some.
- `inspectdb`: a foreign key to a column other than `id` gets `on = ".."`. On PostgreSQL each column of a composite key names its own partner, and a read-only login sees foreign keys.
- `inspectdb`: `numeric(12, 3)` gets `max_digits` and `decimal_places`, and `citext` gets `citext`.
- `inspectdb`: on PostgreSQL a view that the login does not own no longer stops the run.
- `inspectdb`: on SQLite only a lone `INTEGER` primary key is `Auto`. On MySQL a hidden auto-increment key is `Auto` too.
- `inspectdb`, `dumpdata` and `flush`: on SQLite a table such as `sqliteish` is no longer taken for one of SQLite's own.
- `inspectdb` and `startapp`: a table or app named `option`, `string` or `vec` gives code that compiles.
- `loaddata` and data migrations: a whole number above 2^53 for a `Decimal` keeps every digit.
- `startapp`: the starter model does not take the table of a model you already have.
- `startapp --with-manage-bin`: the binary reads `.env`, and a tenancy one the settings files too. The command also names the `default-run` line that `Cargo.toml` then needs.
- `Cli::nest_with`: two routers under the same prefix work. Before, the server stopped at start.
- `make:notification`: the code no longer sends from `noreply@example.com`, so your configured sender is used.
- Migration errors wrapped in `RustangoError` give the same exit code as bare ones.
- `[database] sqlite_synchronous` is read in any letter case, as its environment variable is.
- `cargo rustango new`: the `docker run` line in the `Dockerfile` fits the database of the project.
- `ModelForm`, `ModelFormFor` and the admin's forms never set the soft-delete column. Before, a posted value could delete or restore a row.
- `ModelFormFor`: a left-out field that has a column default is no longer required, and an update never sets the primary key.
- `ModelFormFor::validate_unique_together` and `check_unique_together` no longer show the database's error text when the check itself fails. The cause is in the log.
- ViewSet: a rule the database checks only at commit answers `409` for an update and a bulk create too. Before, it was a `500`.
- ViewSet: a NUL byte in any list parameter is a `400`, also one that only a filter backend reads. The `Params` extractor refuses it too. Before, PostgreSQL answered with a `500`.
- ViewSet: `Retry-After` of a throttled request rounds up. Before, a client could come back up to a second too early.
- `ListView`: a page past the end shows the last page, as the admin does. Before, it was empty.
- `?ordering=a, b` works with a space after the comma, and a `ListView` ignores spaces around the name.
- `ListView`: a name in `filter_fields`, `search_fields` or `ordering_fields` that the model does not have is logged at start.
- `DeleteView`: a refused delete answers in the app's error format. Before, it was plain text.
- OpenAPI: a blank choice, a nullable item of a list or a map, and the JSON type of array, range, vector and hstore fields are described as the API sends them.
- OpenAPI viewer pages work with a nonce in the `Content-Security-Policy`.
- Template filters: `intcomma`, `format_number`, `format_currency` and `floatformat` format a `Decimal`. Before, they gave it back as it was.
- Template filters: `ljust`, `rjust`, `center`, `striptags`, `capfirst`, `addslashes` and `urlizetrunc` take a number, and `length_is` and `urlizetrunc` take a named argument.
- `truncatechars_html` keeps a text that is exactly as long as the limit.
- Email templates: an error inside a template is reported as one. Before, it could be reported as a missing template.
- `Translator::has_locale` finds the shorter forms that `translate` uses, such as `zh-Hant` for `zh-Hant-TW`.
- `parse_duration` reads a lower-case `t`, as in `p1dt12h`.
- Outbound HTTP: a failed name lookup is tried again under an egress guard too.
- OAuth2 and SSO calls send a `User-Agent`; GitHub refuses calls without one. `client_credentials` token calls send the client's own.
- `admin(...)`: a misspelled field or widget name, or an entry that cannot be read, is a compile error. Before, it was dropped.
- Two `admin(...)` or two `audit(...)` attributes on one model add up. Before, the first was lost.
- `ordering` in `admin(...)` and `#[viewset(...)]` takes `+field`, as `default_order` does.
- A refused insert, upsert or `bulk_insert` puts the generated key and timestamps back. Before, a second try kept the old time.
- `bulk_insert` fills `auto_now` and `auto_now_add` in the rows you gave it.
- `find_or_insert` inserts a row that names its own key. Before, it answered `RowNotFound`.
- `bulk_update` and `save_partial` take a field name or its column. Naming one twice is fine.
- `delete_where` takes a lookup such as `"views__gte"`, as `update_where` does.
- A model whose key is a Rust keyword (`r#type`) can use `fresh` and `increment`.
- Audit log: an `auto_now_add` time changed only in memory is not logged as a change.
- SQLite: the audit log has the old value of a `Decimal`, and a generated `Decimal` column is read back after an insert.
- `reverse_has(child_fk_column = "...")` takes the child's field or its column everywhere.
- A filter through a relation (`author__age`) and on part of a date (`created__year`) refuses a value of the wrong type.
- `filter("views__icontains", "4")` works on a number, as `Q::like` does.
- `where_raw`: a misspelled column in a comparison is an error before the query runs.
- ViewSet: a field left out of a POST takes its column default. Before, the serializer rules could refuse it.
- `#[derive(Form)]`: a value that cannot be read gets one error, not a second one about its size.
- A name in a derive attribute that is no Rust name is a compile error at that name, not a panic.
- `SsoError` gives its cause in `source()`; `OperatorError` and `CodeError` pass on the cause of the error they show.
- Purge: on PostgreSQL a purge that cannot tell which database a tenant uses is refused, as on MySQL and SQLite. Before, it went on, and could drop a database another tenant uses.
- Tenancy: a database URL template without `{slug}` is refused, by the provisioning webhook and by the tenant pools. Before, every tenant opened the same database.
- Tenant create, setup, edit, deactivate and purge, and changes to hostnames and saved servers, write one audit row from the registry admin, the command line and the provisioning webhook too. Before, only the operator console wrote one.
- `Range<T>`: reading an empty PostgreSQL range is an error. Before, it was read as a range with no limits, which holds every value.
- Two-factor sign-in: turning it on in the operator console or the bare admin ends the user's other sessions, as in the tenant console. This browser stays signed in.
- Migrations v2: `RUSTANGO_TENANT_MIGRATOR` that is set but is not `user:password` is refused. Before, tenants were migrated as their own login without a word.
- Migrations v2: a rollback with `undo` puts back a deleted row that has a generated or a sealed column. Before, the rollback failed.
- PostgreSQL: after `insert_ignore` or `upsert` with an explicit key in a data step, the sequence moves past that key, as after `insert`.
- Migrations v2: a data step refuses a text longer than its column's `max_length` on every database. Before, SQLite stored it.
- Migrations v2: a data step writes an automatic creation or update time that it leaves out. Before, the insert could fail on an old SQLite table.
- Migrations v2: a data step that goes on after a read hit a lock timeout or a deadlock is tried again, as after a write.
- Migrations v2: `squash --prune` only reads. Before, it made the missing schema of a new tenant.
- Migrations v2: a `dbmigrate down` over tenants stops waiting for another run on SIGTERM, and exits 75.
- Migrations v2: a database that is away during `dbmigrate` gives exit code 1, not 65, and the error names the tenant.
- Migrations v2: a merge of two branches finds a conflict on a column that an index includes or filters by, or that a generated column is computed from.
- Migrations v2: `make` writes an index for a foreign key that has only a partial index, and `adopt` knows the index MySQL adds for a composite foreign key.
- Migrations v2: `squash` and `make` see a table that a `state_only` or `raw_sql` operation makes.
- Migrations v2: `--app project` means the `migrations/` folder for every command, and `make --data-rust` writes no migration file when its stub exists.
- Migrations v2: `make --fill` refuses a uuid for a project that also runs on SQLite, which could not read it back.
- Migrations v2: `check` accepts number defaults such as `+1`, `.5` and `1e5`.
- PostgreSQL: a tenant schema or a `db_schema` with capital letters is found.
- MySQL: `ensure-tenant-roles` under a new secret keeps the previous password while `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` is set.
- PostgreSQL: a start that waits over 30 seconds for another process to build an index says so in the log.
- Admin, audit clean-up: an empty or wrong number is refused. Before, the form cleared by a default rule instead.
- Admin: a read-only audit log table cannot be cleaned either.
- Admin: `/__audit` shows an error when the log cannot be read. Before, it looked empty.
- Audit log: the admin logs the stored value: JSON and arrays as JSON, decimals at their scale. A save that changes nothing there no longer logs a change.
- Audit log: a field the admin shows as a password is also hidden in the entries the ORM writes.
- Admin: audit entries and `post_save` / `post_delete` receivers run after a save even when the browser has gone away.
- Admin: only a live superuser may edit translations or add invites in bulk. Before, a user who had lost the flag still could until the next sign-in.
- Translations: a row saved or deleted on its own admin page shows in the running app at once, as from the editor.
- Translations: the editor shows a read-only table without the form, and refuses a save.
- Admin: a generic foreign key whose columns have other names than their fields shows its target.
- Admin: a generic foreign key to a type that is gone keeps its value on save. Before, the form blanked it.
- Admin home: "Recent actions" links a job to its page under Jobs.
- Admin: read-only inline cells look as they do in the list.
- Admin: an inline row refused for a missing permission says so. Before, it said the table is read-only.
- ViewSets, HTML views, `ModelForm` and runtime tables refuse `.` and `..` as the key of a new row, as the admin does: no page could show it.
- A blank `[admin] title`, `subtitle`, `logo_url` or `theme_mode` counts as unset, so the `[brand]` value is used.
- Admin: deleting a tenant user also deletes its agent keys and passkeys.
- Admin: the bulk-invite page looks like the rest of the admin, and keeps what you typed after an error.
- Admin and operator console: password pages state the full rule, inputs have labels, and screen readers announce errors.
- Operator console: two uploads of a tenant's logo at the same time no longer delete the file in use.

## [0.99.4] — 2026-12-28

### Added

- `RUSTANGO_SERVE_RUNTIME=per-core` serves on one runtime per CPU core, each with its own part of the database pool. Off by default; not on Windows.

### Changed

- `CompressionLayer` reuses its gzip compressor instead of building one per response.
- `Cli` apps allocate about half as much per request with the usual `[server]` and `[security]` settings on.
- `CorsLayer`, `BodyLimitLayer` and `RequestTimeoutLayer` no longer copy the app or box a future per request.
- ViewSet: a `PATCH` with a serializer reads the stored row once, not twice.
- ViewSet and `ListView`: the last page of a list sends no `COUNT`; its rows already show the total.
- Tenancy: the 5-second check for failed tenant migrations sends one statement, not two.
- ViewSet: a create answers from the row its `INSERT` returns, on PostgreSQL and SQLite. A row with a scope, a "view" hook or related rows is still read back.
- ViewSet: an update answers from the row its `UPDATE` returns, on PostgreSQL and SQLite, in the same cases.
- Audit: an audited create or one-row update in a ViewSet or an HTML view records the returned row, without a second read, on PostgreSQL and SQLite.
- Jobs: the idle workers of a database queue share one look per `poll_interval`; before, each worker made its own.
- Templates: `html_tera()` escapes long texts about 3 times faster, with the same output.
- HTML list pages, the admin's included, allocate 15 to 25 % less.

### Fixed

- Tenants created or edited at the same time on MySQL or MariaDB no longer fail with a deadlock.
- A connection the database server closed fails one query, not two.
- MySQL: a ViewSet with write hooks on the tenant tables can no longer give one host to two tenants.

## [0.99.3] — 2026-12-28

### Added

- ORM: `.for_share()` takes a shared row lock.
- ORM: `json_contains` works on SQLite.
- ORM: `QuerySet::to_sql_with_binds` shows a query with its values in the text, for logs.
- ORM: SQL functions `sin`, `cos`, `tan`, `atan2`, `radians` and `degrees`. On SQLite only the last two work; the others return an error.
- Templates: `adapt_filter_safe` and `adapt_function_safe` register a helper whose text is printed as HTML.
- `i18n::set_language_router`: a route that remembers the visitor's language.
- Templates: `available_languages()` lists the languages for a switcher; `register_languages` sets the list.
- Templates have `LANG` and `LANG_DIR` when `LocaleMiddleware` ran: the views, `shortcuts::render` and the error pages.
- `i18n::tera_tags::insert_language` sets both for a mail or a job.
- `html_tera()` knows `translate` and the other language helpers without a catalog.
- `make:views <Model>` writes the HTML pages of a model, with templates and a login in front of the forms.
- `admin::Builder::protect` puts the admin's login in front of your own router.
- Admin: the codename field of role and user permissions suggests the names this admin knows; any other name still works.
- The admin, the tenant admin and the operator console link the rustango docs of your version after sign-in; `[admin] docs_link` changes or hides the link.
- `[admin] session_timeout_minutes` signs a user of the admin or the tenant admin out after that many minutes without a request; off by default.

### Changed

- ORM: a share lock with `.of(…)` locks only the named tables on MySQL too.
- ORM: `Debug` of a `CompiledStatement` shows how many binds it has, not their values.
- Server: `AppBuilder` costs less per request, and every server takes reconnecting clients faster.
- Server: large machines accept connections on several threads, one per four worker threads.
- `rustango::observe` is final: the [stability promise](docs/stability.md) covers it from 1.0.
- Audit log pages show one line per changed field, such as `price: 10 → 12`; the JSON is behind "Full JSON".

## [0.99.2] — 2026-12-26

### Added

- A start page for new projects and `Cli::with_welcome()`: your first model, its table, admin page and API. Outside `dev` and `test` it only says that the app runs.
- `make:viewset` lists the model's fields, leaves out secrets, and mounts the ViewSet. Anyone can read it until you add a guard.
- The `make:*` generators declare the new module in `src/lib.rs`.
- `cargo rustango new --telemetry` makes a project that sends traces and metrics; the menus ask for it too.
- `make:worker` in a telemetry project writes a worker that sends them as well.
- Telemetry: `init()` of `rustango-telemetry` 0.2 traces requests, jobs, scheduled tasks, cache, files, mail and sign-ins without wrappers. See UPGRADING.md.
- Telemetry: a job links back to the request that sent it.
- `rustango::observe`: an `Observer` hears when such work begins and ends. It may change before 1.0.
- `cache::observed`, `storage::observed` and `email::observed` do the same for one you build yourself.
- Telemetry: the start of a server or worker warns when an address is set but nothing sends traces.
- `CONTRIBUTING.md`, `SECURITY.md` and issue forms.
- New guide: Coming from Django.

### Changed

- Admin: a string field with a `max_length` up to 255 is a one-line input.
- Admin: lists show dates as `2026-01-31 14:05:09 UTC`.
- Logging: warnings about stores that count in one process are `debug` when `RUSTANGO_ENV` is `dev` or `test`.
- `cargo rustango new`: `.env.example` sets `RUSTANGO_ENV=dev`, and the SQLite README starts without Docker.
- Notes for 0.80.0 and older are in `history/`.

### Fixed

- Audit: on PostgreSQL, an upsert of a runtime table row that another writer just added is logged as `update`, with its old values.
- Tenants: sibling claims follow a server that gets a new host name, when both names are proven to be one server.
- Tenants: one unreadable tenant row no longer stops migrate, create, `ensure-tenant-roles` or `reseal-tenant-secrets` for the others.
- Tenants: a `migrate-tenant-storage --to schema` that fails late drops the schema it made, so a rerun works.
- Tenants: `migrate-tenant-storage --dry-run` runs every check of the real move.
- Tenants: `repair-tenant` refuses a storage mode that the row's `database_url` contradicts.
- Tenants: a failed create that leaves only its login can be purged.

## [0.99.1] — 2026-12-25

### Fixed

- Upgrades: a tenancy project on engine v2 from before 0.96 migrates to 0.99.
- Upgrades: tenants with their own database login migrate from 0.96–0.98 on the first run.
- Upgrades: migrating corrects a tenant row that names the wrong database kind; `repair-tenant` does too.
- Boot: an app on an old registry stops with `TenancyError::RegistryBehind` and says to run `migrate`.
- `showmigrations`, `check` and `forget-pending` work on a registry that is not migrated yet.
- Jobs: tenants with a slow database no longer wait behind tenants whose database hangs.
- Jobs: on SQLite, a claim survives a `migrate` that adds columns to the job table.
- MariaDB: error 1020 counts as a lost conflict, so `atomic_retry` runs again and an API answers 503.
- Audit: a deadlock, lock timeout or lost connection on the audit row answers 503, not 500.
- ViewSet: a create with an object hook or scope answers 503 for a lost conflict and 409 for a duplicate.
- Tenants: a setup hook that gives up on `create_database` no longer leaves the database behind.
- Media: `purge_orphans` keeps an unconfirmed upload for 1 h 15 min.
- PostgreSQL: `migrate-tenant-storage --to schema` refuses a tenant with tables outside `public`.
- `testkit`: a MySQL or MariaDB test no longer hangs when its scratch database is dropped.

## [0.99.0] — 2026-12-24

### Breaking changes

What to change in your app is in [UPGRADING.md](UPGRADING.md).

- MySQL and MariaDB: `funcs::length` counts characters (`CHAR_LENGTH`), not bytes.
- ORM: `trunc_year`, `trunc_month`, `trunc_day` and `trunc_date` are replaced by `bucket(x, DateKind::Month)`.
- ORM: `bucket` gives a date on every database.
- ORM: `AggregateExpr` has one total form, `Agg { func, arg, distinct }`, plus `CountAll`.
- ORM: `AggregateExpr::Sum("col")` and the other variants are now functions that build the expression.
- ORM: `AggregateQuery::group_by_exprs` holds `GroupExpr`.
- ORM: a negative `limit` or `offset` fails with the new `QueryError::NegativeSlice` when the query is built.
- ORM: `atomic`, `atomic_with` and `atomic_retry` end with the app's own error, any `E: From<ExecError>`.
- ORM: an `atomic` call naming no error (`Ok(())` inside, `.await?` outside) needs `Ok::<_, ExecError>(())`.
- ORM: `DbDriver::default_port` returns an `Option`, because the new `DbDriver::Sqlite` has no port.
- SQLite: `avg` of a `Decimal` reads as `SqlValue::F64`.
- Jobs: `enqueue` and `dispatch` return `JobError::Store`, not `JobError::Queue`, when the database fails to store a job.
- Jobs: a `cancel` whose database fails returns `JobError::Store`.
- Jobs: the `Queue` error (`JobError::Queue`) only means a job the queue refused, such as one without a handler.
- Tenants: `RunKind::ALL` is `[RunKind; 7]`, with the new `RunKind::Setup` for **Rerun setup**.
- Tenants: `DatabaseNameTemplate::parse` returns `TemplateError`.
- Tenants: a name-only create missing a slug, database name or server returns `TenancyError::Naming(NamingError)`, not `Validation(String)`.
- Tenants: `provision::default_server` returns `DefaultServer`.
- ViewSet: a cursor on a `requires_perm` column does not mount.
- ViewSet: `many(writable)` over a link table with a soft delete or global scopes does not mount.
- ViewSet: a throttle counts per signed-in user inside their tenant, else per IP; `ThrottleKey::Ip` counts per IP.
- ViewSet: without the `tenancy` feature, only a `SessionLayer` login (feature `sessions`) counts as a throttle user.
- Throttling: `KeyBy::User` and `KeyBy::UserRoute` count a `SessionLayer` login as one user.
- Throttling: `ThrottleRule` is `#[non_exhaustive]`; build it with `ThrottleRule::new(max, window_secs)`.
- Runtime models: they moved to the new crate `rustango-dynmodels`.
- Runtime models: `rustango::dynmodel` and the feature `dyn_models` are removed, also from `batteries`.
- Runtime models: the log target is `rustango_dynmodels`, and `DynModel::pk` returns an `Option`.
- Auth: login, CSRF and single sign-on cookies are `Secure` unless `RUSTANGO_ENV` is `dev` or `test`.
- Auth: `Secure` cookies also apply to apps that do not use `manage`.
- Auth: `[security] secure_cookies` and `set_secure_cookies` still override, and the log says how to use plain HTTP.
- Config: a complete set of `DB_HOST`, `DB_USER` and `DB_NAME` wins over `DATABASE_URL`, also for migrations.
- Config: an incomplete `DB_*` set beside a URL is ignored, including one lacking the URL's password or TLS option.
- Config: a `DATABASE_URL` from the shell wins over `DB_*` from `.env`.
- Config: one warning names the database address in use, without the password.
- Migrations: the data step hash ignores the Rust compiler, comments, spaces, line breaks and trailing commas.
- Migrations: formatter-added or removed braces, and a comma after a closure's last parameter, still change the hash.
- Migrations: `apply` accepts old data step hashes and replaces them.
- CLI: wrong arguments to any `manage` command exit with 65, including tenant, `run-server`, `run-workers` and `ArgSpec` commands.
- CLI: wrong arguments give the new `TenancyError::Usage` or `MigrateError::Usage`.
- CLI: commands without arguments, such as `status`, `about` and `createeventstable`, refuse one.

### Added

- Admin: rows of runtime tables appear in the normal list, form, delete, bulk delete and audit log pages.
- Admin: runtime table pages need `rustango-dynmodels` with feature `console`. Guide: [runtime models](docs/runtime-models.md#pages-in-the-admin).
- Admin: views and summary tables of runtime models are read-only lists with sort, filters and export.
- Admin: lists sort by clicking a column header, or with `?sort=title` and `?sort=-title`, on listed non-secret columns.
- Admin: forms and inline rows show a foreign key as a `<select>` of the rows the user may see.
- Admin: more than 100 target rows give the `autocomplete_fields` search input, also for an inline's child model.
- Admin: a labelled GET custom view gets a button on its table's list page, or a row's page for `{param}/path`.
- Admin: `AdminAppHeading` sets your own title over an app in the side menu and home page.
- Admin: schedules are listed under "Schedules" instead of "sched".
- Admin: `create-admin-role --perm` takes the permissions of runtime tables.
- ORM: totals over a formula, such as `sum(Sale::price.f() * Sale::qty)`, also with a joined column.
- ORM: formula totals of whole numbers are 64-bit, with an error past that.
- ORM: formula totals of a `Decimal` stay exact, and mixing a `Decimal` with a float is refused.
- ORM: `bucket(x, DateKind::Month)` gives day, week, month, quarter and year date buckets.
- ORM: date buckets use UTC or a fixed offset and your first day of the week; `.dates()` takes weeks and quarters.
- ORM: `.group_by_expr("month", expr)` groups by an expression and returns its value.
- ORM: `decimal_div(a, b)` divides with 10 decimal places on every database, giving `NULL` for a zero divisor.
- ORM: aggregates take the field name too, such as `sum("author")` for a field stored in `author_id`.
- ORM: `RetryError` shows `atomic_retry` the database error inside an app error; only a conflict reruns the block.
- ORM: `TenancyError`, `MigrateError` and other framework errors holding an `ExecError` implement `RetryError`.
- Runtime models: `rustango-dynmodels` has the feature `tables`, where `TableEditor` creates and changes tables at run time.
- Runtime models: tables support relations, indexes, checks, calculated columns and a change history.
- Runtime models: queries follow relations, and many rows are written in one call.
- Runtime models: CSV import and export, saved questions as views, and summary tables refreshed by a job.
- Runtime models: formulas can be named, and the database can keep old versions of a row.
- Runtime models: the "Warehouse" admin page manages tables and questions. Guide: `docs/data-warehouse.md`.
- Runtime models: a new named formula definition is checked against rows, limits and views before anything changes.
- Runtime models: old row versions carry the time of the write and never mix two columns or tables.
- Runtime models: `get_or_create`, `update_or_create`, `insert_missing`, `update_many` and `defer` work on runtime tables.
- Runtime models: many-row calls can run in your own transaction (`_on`).
- Runtime models: named validators such as `email` and `url` apply to runtime columns.
- Runtime models: the form and REST API name the broken rule and its formula.
- Tenants: create from a name only with `ProvisionRequest::named("Acme Corp")`, `create-tenant "Acme Corp"`, webhook, console or admin.
- Tenants: the webhook payload for a name-only create has `display_name` and no `slug`.
- Tenants: a name-only create derives a lowercase ASCII slug, adding `-2`, `-3` when taken; a given slug wins.
- Tenants: a name without a storage flag uses the default saved server, also on PostgreSQL.
- Tenants: `tenancy::slug_from_name` makes the same slug, and `create-tenant` gains `--slug`.
- Tenants: `[tenancy.provision]` `database_name` templates new database names with `{slug}`, `{slug_underscored}` and `{random:N}`.
- Tenants: `[tenancy.provision]` `default_server` picks the server for requests that name none.
- Tenants: set the name template in code with `tenant_database_name` on `Cli`, `Builder` and `TenantPools`.
- Tenants: `TenantPools::tenant_database_name_template` is available.
- Tenants: taken random names are redrawn, and names must match the `[tenancy.schema_aliases]` pattern before anything is made.
- Tenants: `on_tenant_provisioned(|ctx: ProvisionContext| …)` runs after migrations and the first admin, before the tenant goes live.
- Tenants: `ProvisionContext::step` logs a step, and `on_rollback` registers an undo.
- Tenants: `ProvisionContext::create_database` makes another database on the tenant's server, dropped on rollback and purge.
- Tenants: `on_tenant_purged` runs in a purge, and `tenant_status` fills a status panel.
- Tenants: `on_first_admin` lets the app create the first admin with its own set-password link (`AppAdmin`, `Handover::ByApp`).
- Tenants: **Rerun setup**, `rerun_setup` and `TenantProvisioner::setup_in_run` rerun setup hooks on a live tenant.
- Tenants: the registry admin has **New tenant** and **Tenant actions** (status, app databases, Rerun setup, Purge).
- Tenants: `provision::set_admin_provisioner` installs these for your own registry admin; the server does it when provisioning is on.
- Tenants: `TenantProvisioner` gains `complete`, `has_setup`, `tenant_status` and `database_name_rule`.
- Tenants: `TenantProvisioner::dry_run` returns `DryRun` with slug, server, database name and host.
- Tenants: the console's **Test connection** shows the names a create would use.
- Tenants: new `ProvisionEvent::App`, `ProvisionEvent::DatabaseNamed`, `ProvisionStep::AppSetup`, `AppDatabase` and `AppRollback`.
- Tenants: new `OperationStep::AppCleanup`, `DropAppDatabases`, `TenancyError::ProvisionHook` and `TenantDatabase::made_by_app`.
- Tenants: new `decommission::Report::app_databases_dropped`.
- Tenants: `[tenancy]` `max_cached_database_pools`, `database_pool_max_connections`, `max_cached_scoped_pools` and `scoped_pool_max_connections` size tenant pools.
- Tenants: unset pool settings keep defaults, `0` stops the start, code wins, and new projects list them commented out.
- Config: `[database]` takes `driver`, `host`, `port`, `user`, `password`, `password_file`, `name` and `params`.
- Config: the `[database]` parts also work as `RUSTANGO__DATABASE__*`.
- Config: a tenant's `database_url` can be `env://ACME_DB_*`, built from `ACME_DB_HOST`, `ACME_DB_USER` and so on.
- Config: `DB_HOST` can be a socket path or an IPv6 address.
- Config: `rustango::env::load_dotenv()` replaces `dotenvy::dotenv()` and remembers which variables came from `.env`. See UPGRADING.md.
- Logging: `[audit] redact_paths = ["/t/{token}"]` and `AccessLogLayer::redact_path` hide secrets in paths.
- Logging: redacted paths read `/t/[redacted]` in access log, request span and panic line; `{*rest}` hides the rest.
- CLI: `ArgError::new` lets your own command refuse a bad value with the built-in exit code.
- CLI: `check --deploy` warns when a tenant pool cap is below the number of active tenants.
- Errors: `Cli::error_pages` and `ErrorPagesLayer::navigation_only`.
- Errors: `ErrorCode` lists all error codes, with `ApiError::from_code` and `ApiError::with_retry_after`.
- Errors: `ApiError::unavailable` sends a 503 with your own text.
- Cache: `Cache::incr_within(key, by, max, ttl)` increments only up to `max`; wrappers around another cache should forward it.
- Telemetry: the new crate `rustango-telemetry` 0.1.0 sends request spans, custom spans and request metrics to an OpenTelemetry collector. Guide: `docs/telemetry.md`.
- Telemetry: logs are exported when asked, and log lines name their `trace_id` and `span_id`.
- Telemetry: spans never hold the real path or query, and hold error texts only when asked.
- Telemetry: an outside caller's trace is linked, not joined.
- Telemetry: each process has its own instance id, so pods can share a service name.
- Telemetry: each database query has a span named after its words and tables; SQL text is never sent.
- Telemetry: admin and operator console spans, such as `GET /admin`, carry no table names or keys.
- Telemetry: spans for background jobs (`traced_queue`), outbound calls (`send`) and work outside requests (`task`).
- Telemetry: spans for cache, files, mail and sign-ins, without keys, file names, addresses or error texts.

### Changed

- Admin: the form says "Your changes were not saved." above its errors.
- Errors: a missing row is a 404, a duplicate a 409, and a lost conflict or outage a 503 with `Retry-After`.
- Errors: these statuses apply in handlers, ViewSets, media and tenant lookups; see the table in UPGRADING.md.
- Errors: a timeout has the code `gateway_timeout`.
- Errors: 5xx `ApiError` text goes to the log, never to the client, also without an error format.
- Errors: browser page loads ending in 4xx or 5xx get an HTML error page in `server::Builder`, `AppBuilder` and `Cli`. See UPGRADING.md.
- Errors: API clients, `fetch`, htmx, `HEAD` and an app's own HTML errors are unchanged. See UPGRADING.md.
- Errors: `[errors] enabled = false` or `.error_pages(None)` turns error pages off. See UPGRADING.md.
- Errors: refused page loads get an error page in HTML views, admin, operator console, IP filter and maintenance mode.
- Errors: the `*_or_401` and `*_or_403` gates also show error pages; status is unchanged and API clients get JSON.
- Errors: a page for a logged error shows its id (`error_id` in your own templates).
- Scaffolding: new projects use `DB_DRIVER`, `DB_HOST`, `DB_USER`, `DB_PASSWORD` and `DB_NAME`, without `dotenvy`.
- CLI: `about` prints `database:` instead of `DATABASE_URL:`, and database messages name both styles.
- ViewSet: throttles count in the app's shared cache when there is one, so all servers share one limit.
- ViewSet: without a shared cache each process counts alone and boot says so.
- ViewSet: shared throttling needs no new feature; Redis needs `cache-redis`.
- ViewSet: a database cache needs its own pool when `atomic_requests` is on.
- ViewSet: each mount has its own throttle budget, by full path.
- Auth: the server warns at start when settings turn `Secure` cookies off and `RUSTANGO_ENV` is unset.
- Auth: without `manage`, central-host single sign-on may use plain cookies on the `test` tier too.
- Tenants: a purge waiting on another session's lock fails after about 15 seconds with `TenancyError::InUse`.
- Tenants: a purge that fails with `TenancyError::InUse` drops nothing and can be run again.
- Tenants: a purge deletes media files only after the database or schema is dropped, from a list written first.
- Tenants: a purge never deletes files of a database the tenant no longer has.
- Tenants: a purge stops asking a disk after five failures in a row and reports what is left.
- Tenants: a partial purge fails with the new `TenancyError::PurgeStopped`, naming what is gone and holding the report.
- Tenants: PostgreSQL drops a tenant's schema and sibling schemas together; MySQL drops the tenant's database before siblings.
- Tenants: `decommission` records a purge as a run.
- Tenants: a closed tab or request timeout no longer stops a purge; a panicked purge can be rerun at once.
- Tenants: the registry admin's **Purge** deletes logo and favicon files.
- Tenants: apps building their own `Provisioner` name brand file storage with `Provisioner::with_brand_storage`.
- Tenants: a login that a purge or storage move cannot drop is turned off, and `LoginError::Kept` lists it.
- Tenants: a login that owns a database or data stays on.
- Tenants: a purge or password change refused due to another one says when it was last seen and when to retry.
- Tenants: of two simultaneous purges or password changes of one tenant, the second is refused.
- Tenants: a purge waits for other servers to see the tenant off before listing media files.
- Tenants: that wait is `RUSTANGO_HOST_GEN_CHECK_SECS` times two, 10 seconds by default.
- Tenants: keys of pending uploads are in the new `Report::media_pending`, as their files may still arrive.
- Tenants: database names on a saved server may hold `_`, and MySQL grants escape it.
- Tenants: `create-tenant <slug>` on MySQL or SQLite without `--database-url` or `--server` uses the default saved server.
- Tenants: the console's New tenant form asks for the name first, with an optional slug under **Advanced**.
- Tenants: with several saved servers and no `default_server`, a name-only create fails with `NamingError::NoDefaultServer`.
- Tenants: `migrate-tenant-storage` refuses a tenant with databases its app made.
- Jobs: the queue uses the ORM with the same schema, so 0.98.0 and 0.99.0 workers can share a database.

### Fixed

- Admin: the detail page keeps the line breaks of long text.
- Admin: the bulk menu lists only actions the user may run, including "Delete selected".
- Admin: an empty nullable `color` or `range` field stays empty on save, with a "No value" box to clear it.
- Admin: a refused form explains errors in plain words and marks the input, also in inline rows.
- Admin: the save bar sits flush at the end of the page.
- Admin: saving writes only the fields you changed, including inline rows, runtime tables and tenant users. See UPGRADING.md.
- Admin: an unchanged save or inline row writes nothing: no update, audit entry, signal or hook call.
- Admin: when two users change the same field, the last save wins.
- Admin: unedited text keeps its line breaks, and edited text is saved with LF.
- Admin: an inline edit updates the child's `auto_now` columns.
- Admin: **Save and continue editing** opens the edit form again.
- Admin: a filter chip for rows without a value says "no value".
- Admin: a page past the end shows the last page.
- Admin: an empty filtered, dated or trash list no longer says the table has no rows.
- Admin: saving keeps line breaks in one-line fields and outer spaces in email and URL fields.
- Admin: a refused form asks for a typed password again and keeps a hand-typed slug.
- Admin: forms no longer offer staff blank inline rows, Delete boxes or "Save and add another" without the permission.
- Admin: a refused duplicate names and marks the fields by label, also for multi-field keys and inline rows.
- Admin: an untouched save keeps a non-`#rrggbb` colour or out-of-range number, held by a ticked "Keep" box.
- Admin: a bulk action returns to the same list with its filters, search, order and page.
- Admin: "Delete selected" asks on its own page with the row count; scripted posts are not asked.
- Admin: rows with text keys `new` or starting with `__` open and save; keys `.` and `..` are refused.
- Admin: a foreign key the database refuses marks its input; on SQLite only when the model has one foreign key.
- Admin: an inline panel offers no more blank rows than `max_num` leaves.
- Admin: the admin and operator console keep the username after a refused sign-in.
- Admin: the home page shows "Audit Off" only to users who may read the audit log.
- Admin: the home page lists runtime tables, as the side menu does.
- Admin: a read-only date and time is no longer cut off.
- Admin: tenant pages respect the row scope and object permissions of `rustango_orgs`.
- Admin: the operator console's tenant and shared SSO forms write and audit only changed fields.
- Admin: lists, facets and suggestions never name a row by a secret `display` field, only the primary key.
- HTML views: template views with `with_fk_display(true)` hide secret `<column>_display` values, showing `set` for a secret key.
- Forms: size-limit refusals are in plain words, also behind the CSRF check.
- Forms: file upload forms pass CSRF with `{{ csrf_input | safe }}` without JavaScript, when the token precedes the file.
- Forms: the CSRF check reads at most 64 KiB and never holds the file in memory.
- Forms: `ModelForm::for_update(..).save(..)` and `PreparedSave::commit` fail when the row is gone. See UPGRADING.md.
- Forms: a JSON text array takes only strings, and array columns never take a `null` item.
- ViewSet: `upsert_on_put()` keeps decimal digits when the body omits the key.
- ViewSet: with `strict_bodies(true)`, `PUT` can replace a row keyed by the primary key, including renamed keys.
- ViewSet: a `PUT` via `lookup_field` or `upsert_on_put()` returns `400` when body and URL keys differ. See UPGRADING.md.
- ViewSet: without `ordering_fields`, `?ordering=` no longer sorts on a `requires_perm` field the caller lacks.
- OpenAPI: request bodies omit server-set fields: the nested parent key and the `OwnedBy` owner column. See UPGRADING.md.
- OpenAPI: your own filter backends name such fields in `ViewSetFilter::pinned_fields`. See UPGRADING.md.
- ORM: `floor`, `ceil` and bit operators return one type on every database.
- ORM: `%` on a `Decimal` or float is refused with a hint.
- ORM: a `Decimal` constant works in a formula, such as `price * dec!(1.2)`.
- ORM: a `sum` over a joined decimal or float column keeps its fraction. See UPGRADING.md.
- ORM: misspelled columns in aggregates or `having` fail with `QueryError::UnknownField` when the query is built.
- ORM: `annotate_sum` and siblings check many-to-many targets too.
- ORM: `union`, `union_all`, `intersection` and `difference` return a branch's compile error instead of panicking.
- ORM: filters, joins, `distinct`, `select_related` or scope changes after a set operation fail with `QueryError::AfterSetOperation`.
- ORM: after a set operation, `earliest` and `latest` read merged rows and fail on nullable columns.
- ORM: `none()` before a set operation empties only that queryset.
- ORM: `delete`, `update`, `prune` and `prune --pretend` on `distinct_on` querysets fail with `QueryError::DistinctOnDml`.
- ORM: `==` on two `SelectQuery` values compares `distinct` too.
- ORM: custom user models on `rustango_users` drive FK write checks, `where_has` scopes, template views, fixtures and content types.
- ORM: `atomic_requests` reads a write body, up to 2 MiB, before opening its transaction.
- SQLite: `funcs::ceil` and `funcs::floor` work.
- SQLite: relation totals such as `annotate_sum` over a `Decimal` read back as `Decimal`. See UPGRADING.md.
- SQLite: reading a runtime table after another connection changed a column type sees the new type.
- SQLite: a multi-statement delete on your own connection waits for another writer.
- MySQL: an integer `sum` too big for `i64` is an error on MySQL and MariaDB. See UPGRADING.md.
- MySQL: `update` reading a column it also sets, via JSON path, subquery or table name, reads the old value.
- MySQL: two such update values that need each other's column are refused, on MariaDB too.
- MySQL: `x IN (...) AND y >= ...` uses an `(x, y)` index for the range again, on MariaDB too.
- MySQL: job queue names differing only in case or accents stay separate, on MariaDB too. See UPGRADING.md.
- MariaDB: `DateTime<Utc>` before 1970 or after January 2038 is stored; earlier NULL rows stay, so check nullable columns.
- MariaDB: a nullable column without a default is read as having none in runtime model comparisons.
- Runtime models: `flush`, `dumpdata` and `loaddata` skip `rustango-dynmodels` tables.
- Migrations: comments, line breaks, trailing commas or a new compiler no longer mark applied data steps changed.
- Migrations: `dbmigrate down` after a partial run undoes every operation that ran.
- Migrations: `dbmigrate apply --resume-forward` restores every operation the rollback undid.
- Migrations: rolling back a drop with `"restore": "archive"` is fast on big tables, using an index.
- Migrations: SQLite batched steps with a uuid batch key run.
- Migrations: a fleet migration that ends at once leaves no late heartbeat write.
- CLI: `--help` exits with 0 on every `manage` command, including `createeventstable`, `db:dump` and `db:restore`.
- CLI: `cargo rustango new` exits with 2 for a wrong argument.
- CLI: `create-user` and `create-superuser` report a taken username or email.
- CLI: `create-user` names them only for that clash; other unique errors print the database error.
- Scaffolding: new projects no longer reference rustango's own issues in `docker-compose.yml` or `config/prod_settings.toml`.
- Scaffolding: `cargo rustango new --rustango-path` writes a relative path into `Cargo.toml`.
- Auth: database failures no longer count second-factor codes as wrong; sign-in, JWT and SSO answer 503 with `Retry-After`.
- Auth: unreadable SSO rules for a password also give 503 without counting against lockout, HTTP Basic included.
- Auth: password reset and set-password pages answer 503 with `Retry-After` when the database is busy or down.
- Auth: `AuthFlowError::Database` holds a `DatabaseFault` that tells busy or down from other failures.
- Auth: an impersonating operator gets 503, not the login page, when ended sessions cannot be read.
- Auth: valid access, refresh and MCP tokens get 503 with `Retry-After` while the revocation store is unreadable.
- Auth: `login_required`, `user_passes_test`, `permission_required` and `_or_401`/`_or_403` forms answer 503 on failed reads.
- Auth: two-factor pages `/account/totp`, `/account/totp/disable` and `/login/totp` work in app-routed projects. See UPGRADING.md.
- Auth: two simultaneous sign-ins with an old password hash both stay signed in.
- Auth: app users' login sessions work without `sso`, via `tenancy::member_session` with `CurrentMember` and `logout`.
- Auth: names in `tenancy::member_auth` stay.
- Auth: `member_session::mint_cookie_for` sets the right cookie path for path-prefix tenants.
- Auth: `hmac_auth::sign_now` includes nanoseconds, so equal requests in one second get different signatures.
- Auth: shared Microsoft SSO tenant overrides without `allowed_idp_tenants` keep the directory pin and verified emails.
- Auth: central SSO from a path prefix returns to the apex where it began.
- Auth: SSO invites for a whole domain require "Max uses" on edit too.
- Auth: role and grant functions, including `seed_reserved_codename`, refuse over-long names with `GrantRefusal::TooLong`.
- Auth: `max_codename_len()` and `max_role_name_len()` give the name limits.
- Errors: database restarts or outages give 503 with `Retry-After`, including job storing and login user reads.
- Errors: generated API, HTML views, admin and operator console answer 503 while their database is down.
- Errors: tenant sign-in, admin, logout and `/api/auth` routes answer 503 while the tenant's database is down.
- Errors: a silent registry database makes the tenant lookup time out with 503.
- Templates: the `querystring` filter example no longer gives two question marks.
- Docs: they no longer claim OpenTelemetry layers join incoming traces from span fields; `rustango-telemetry` reads the header.
- Server: route layers are built once on every serve path, so state such as `ConcurrencyLimitLayer` is shared.
- Jobs: tenant workers start every job they find, not one per look.
- Jobs: tenant workers start jobs for a free queue within 250 ms when another queue or limit key is full.
- Jobs: a hung registry database no longer slows tenant jobs.
- Jobs: slow or hung tenant databases no longer delay jobs of tenants on other servers.
- Jobs: tenant pool builds by requests and job workers are limited separately; workers and sweeps get 600 per minute.
- Jobs: a `max_pool_builds_per_minute` you set stays one total for requests and workers.
- Jobs: a stopped run is recorded as `lost` even when the database takes up to a second.
- Jobs: a locked history table on MySQL or MariaDB no longer keeps a tenant job waiting for reclaim.
- Jobs: shutdown takes at most two seconds beyond `shutdown_grace`.
- Jobs: `DatabaseJobQueue` frees a dead worker's limit seat in an unused queue after its lock is 5 minutes old.
- Jobs: claims, heartbeats and sweeps time out on a silent database host, and claimed jobs keep their attempt.
- Jobs: a write of a job's result frees its worker after 30 minutes.
- Jobs: a worker keeps its hold while writing a job's result, for at most 30 minutes.
- Jobs: dead-lettered and fatally failed jobs record their real `attempts` count.
- Jobs: `InMemoryJobQueue` cancel of a job waiting on a full `JobLimit` no longer strands later jobs.
- Jobs: `TenantQueue` is `Clone`.
- MCP: rows changed by tools are audited under the agent (`mcp:agent:<id>`).
- Tenants: two simultaneous creates with the same name both succeed; the second takes the next slug and never cleans up the first.
- Tenants: a create with your chosen taken slug, schema or database name fails with `TenancyError::Taken`.
- Tenants: the missing `RUSTANGO_TENANT_ROLE_SECRET` error says how to make one.
- Tenants: the taken-login error explains logins left by hand-dropped databases and when to drop them.
- Tenants: a tenant purged and recreated by another process gets a new pool on a running server.
- Tenants: `TenantPools::ddl_pool(org)` always returns its own pool. See UPGRADING.md.
- Tenants: `migrate-tenant-storage` refuses a tenant with sibling schemas from `[tenancy.schema_aliases]`.
- Tenants: `migrate-tenant-storage` checks `pg_dump` and `psql` before taking the tenant offline.
- Tenants: switching to a derived login reports an aborted transaction as itself.
- Tenants: a purge stopped after dropping the database can be rerun on MySQL, MariaDB or own-login tenants.
- Tenants: after leaving a schema, the old login role is dropped even with rights on types.
- Tenants: the new `LoginError::GrantedByOthers` lists rights the registry login cannot revoke, with ready SQL.
- Tenants: moving a tenant out of a schema another tenant uses keeps that tenant's login role.
- Tenants: a purge checks app-made databases before changing anything and drops them after the tenant's own.
- Tenants: purge and failed setup undo end sessions in app databases; MySQL and MariaDB revoke their grants.
- Tenants: databases a stopped setup may have left are reported, never dropped.
- Tenants: repeating `create_database` regrants rights and recreates a missing database.
- Tenants: a purge and a setup wait for each other.
- Tenants: a run that died before the tenant row existed no longer keeps its slug or database.
- Tenants: cleanup of dead runs never drops a database any tenant URL may name.
- Tenants: the provisioning webhook answers 403 when no slug is free and 503 when a database is in use.
- Tenants: a slug from a name skips open runs' slugs, refused schema or database names, and taken default hosts.
- Tenants: a webhook retry whose slug was taken makes a new one.
- Tenants: `slug_from_name` folds decomposed, Vietnamese and dotted letters through `text::slugify`.
- Tenants: `on_first_admin` gets `FirstAdminRequest::is_rerun` on resume, and the app's admin gets an audit entry.
- Tenants: `ensure-tenant-roles`, including `--check` and `--adopt`, counts `create_database` databases as the tenant's own.
- Tenants: a create killed part way can be resumed with `--resume` or the run page after one hour.
- Tenants: until then, resume says so and activation is refused.
- Tenants: a double click on **New tenant** makes one tenant.
- Tenants: a failed or running create cannot be activated through registry admin or REST on `rustango_orgs`.
- Tenants: too-long display names or path prefixes are refused before the database is made.
- Tenants: a new tenant's row and run link are saved together, so a killed create can be resumed.

### Security

- Auth: the sign-in hand-off value is hidden in logs.
- Auth: SSO `session_ttl_secs` and `superuser_session_ttl_secs` also limit `POST <prefix>/sso/redeem` tokens and refreshes. See UPGRADING.md.
- Auth: `POST <prefix>/logout` ends the session even with an unreadable or empty JSON body.
- Auth: users linked to an "SSO only" provider cannot use a password in `tenancy` plus `sso` builds without `admin-sso`.
- Auth: member sign-in `next` must stay under the path prefix, also after resolving `..`.
- Auth: the tenant admin stores an upgraded password hash only after the second-factor code.
- Auth: `user_login_failed` is sent for every refused sign-in, including `Locked`, bad codes and provider failures.
- Auth: a busy server or database outage sends no `user_login_failed`.
- Admin: deleting a user in an inline row deletes their SSO links.
- Admin: an inline row cannot delete or deactivate the last active operator.
- Admin: inline user adds and edits hash the password and enforce password policy. See UPGRADING.md.
- Admin: unticking `active` in an inline row ends the user's sessions.
- Admin: inline rows run every `AdminDerivedField` hook. See UPGRADING.md.
- Audit: a foreign key to a secret key is logged as `[set]` or `[changed]`; clean old rows with `audit-cleanup`.
- Audit: secret columns are masked for every model sharing a table, including custom user models.
- ORM: `reverse_has(...)` `<name>_exists_expr`, `<name>_not_exists_expr` and `through(...)` skip soft-deleted rows and apply global scopes.
- Errors: unknown-driver and unreadable-password-file errors no longer show the URL or path.
- Media: permission checks parse `POST /uploads/begin`, `POST /collections` and `POST /media/{id}/move` bodies like the handler.
- Jobs: sealed job errors are withheld in `last_error` and dead rows unless `HISTORY_ERRORS` is set. See UPGRADING.md.
- Jobs: without a dead-letter callback, the log shows a dead sealed job's error length and hash unless `HISTORY_ERRORS`.
- Runtime models: admin and REST deletes require rights on rows cascaded or unlinked in other tables.

## [0.98.0] — 2026-12-21

### Breaking changes

What to change in your app is in [UPGRADING.md](UPGRADING.md).

- `PgEventBus::connect` is removed; use `connect_postgres(&pool, EventChannel)`.
- `connect_postgres` names the app, can read a previous secret and uses another channel on the wire.
- `Secrets::require` returns `SecretsError::NotFound` for a missing secret, not `Backend`.
- `SecretsError` gains `NotFound`, `Invalid`, `Denied` and `Unavailable`.
- `rustango::storage::azure::AzureIdentity` is now `rustango::azure::AzureIdentity`.
- `AzureIdentity::workload_identity_from_env()` returns `AzureAuthError`.
- `AzureIdentity` variants are `#[non_exhaustive]`; build them with `client_secret(..)`, `workload_identity(..)` or `user_assigned(..)`.
- The structs behind the `register_*!` macros are `#[non_exhaustive]` and built with `new`; the macros are unchanged.
- An `AdminDerivedField` hook takes one `DeriveContext`.

### Added

- Admin: a Jobs page at `/__jobs` lists waiting, running and dead jobs, with retry, cancel and delete. See UPGRADING.md.
- Jobs page: codenames `rustango_jobs.view`, `view_payload`, `manage` and `delete` guard it; sealed payloads are never opened.
- Jobs page: the audit log keeps only the error's length and hash.
- Jobs page: `ProtectedJob` blocks cancel and delete for a job type, and `AdminViewCtx::job_url` links to a job.
- Jobs page: a retry keeps the job's id, queue, unique key and limit.
- Jobs page: a running job shows its start time, and the page shows how long the oldest due job has waited.
- Jobs page: a list read stops after five seconds on PostgreSQL, MySQL and MariaDB.
- Jobs: `run_history(RunHistory::new())` on `DatabaseJobQueue` and `TenantJobs` records every ended run in the job's database; off by default.
- Jobs: a history row that cannot be written never changes the job.
- Jobs: read run history on the new History tab or with `runs`, `last_runs` and `run_summary`; `JobState` gains `Finished`.
- Jobs: old good runs are deleted after 7 days and others after 90; `purge_failed_after` does the same for dead jobs.
- Jobs: `HISTORY` and `HISTORY_ERRORS` on a job type limit what it records; `forget_runs` blanks one job's errors.
- Jobs: a sealed job's error is stored as a length and a hash.
- Jobs: `JobCtx::enqueue` queues a follow-up in the same queue and, on a tenant worker, the same tenant.
- Jobs: inside `atomic` on `JobCtx::pool`, a follow-up joins the block; `pool` is `None` on the in-memory queue.
- Jobs: `TenantJobs::queue(QueueLimits::new(QueueName))` runs named queues per tenant, each with its own per-tenant places and worker cap.
- Jobs: `TenantQueue::queue(name)` dispatches to a named queue, and follow-ups stay in it.
- Jobs: `TenantJobs::per_tenant_cluster(n)` and `Dispatch::limit(JobLimit)` limit jobs across all processes, through the tenant's `rustango_job_gate`.
- Jobs: `DatabaseJobQueue` and `InMemoryJobQueue` honour limits; a limited job is not starved, and a dead pod's seat is freed.
- Jobs: `DatabaseJobQueue::states` reports stored job ids as waiting, running, failed or, with run history, `Finished`; do not read `Finished` as absent.
- Jobs: `PgJobQueue::pool`, `TenantQueue::pool` and `TenantQueue::tenant` tell where a queue keeps its jobs and for whom.
- Jobs: `TenantJobs::on_tenant_ready` runs a hook per tenant once its job tables are ready, with backoff retries on failure.
- Schedules: new crate `rustango-schedules` 0.1.0 keeps interval and cron schedules in the database, with time zones, code seeds and run now.
- Schedules: one start per period however many servers run, for single databases and per tenant.
- Schedules: the `admin` feature adds pages to see, add, edit, switch, run and reset schedules, with per-action permissions and audit.
- Schedules: a schedule's page lists its last 20 runs, including ones that started nothing; `keep_runs` sets retention (90 days).
- Schedules: the schedule page links its last job to the Jobs page, and the clock job cannot be cancelled or deleted there.
- `make:worker` writes a queue with the run history on.
- ViewSet: `detail_action` and `list_action` add routes that run only after codenames, scopes and object-permission hooks pass.
- ViewSet: `DetailCtx::in_tx` locks and checks the row again.
- ViewSet: `RouteAction` sets codenames, a throttle, the object-permission hook and OpenAPI body shapes; a misspelt hook name does not mount.
- ViewSet: `ViewSetThrottle::with_actions` limits all actions without their own rule, each method with its own count.
- ViewSet: `ViewSet::nested_under(Nested::new(..))` serves rows under one parent, checks the parent first and pins the foreign key.
- ViewSet: `ViewSet::bulk_destroy(max)` lets `DELETE` on the collection delete many rows by key, all or nothing.
- ViewSet: `WriteHooks::missing_on_bulk_delete` can answer `OnMissing::Skip`; a parent and its cascaded child may be deleted together.
- ViewSet: `ViewSet::openapi_paths` describes actions, bulk delete, parent keys, nested `404`s, lookup fields, `upsert_on_put` and singletons.
- ViewSet: `ViewSet::write_hooks` runs your code before and after create, update and delete, in the row's transaction.
- ViewSet: hooks can change values, write other rows or stop the write; stored values are checked again.
- ViewSet: a deadlock repeats the hooked write once, and `ctx.after_commit(..)` runs work after the row is saved.
- ViewSet: `ViewSet::hook_timeout` limits hook time, 10 seconds by default.
- ViewSet: `ViewSet::envelope(Envelope::new("data").field("status", "success"))` wraps every success body, also in OpenAPI; errors stay outside.
- ViewSet: `ViewSet::page_size_param("per_page")` and `PageLinks::page_size_param` rename the page-size query key.
- ViewSet: `list_serializer`, `retrieve_serializer`, `create_serializer` and `update_serializer` set a serializer per action; `serializer` covers the rest.
- ViewSet: writes answer with the retrieve serializer, and lists load only the relations they show.
- ViewSet: `ViewSet::openapi_schemas("Post")` gives one named schema per shape.
- ViewSet: `ViewSet::unpaged(max_rows)` sends a short list at once and answers `400` when there are more rows.
- ViewSet: `ViewSet::lookup_field("slug")` names rows in URLs by a unique field, matched exactly on every backend, also in `Location`.
- ViewSet: `ViewSet::upsert_on_put()` makes `PUT` on a missing key create the row, with the create codename and rules.
- ViewSet: `ViewSet::singleton()` serves one filtered row at the prefix with `GET`, `PUT` and `PATCH`.
- Serializers: `#[serializer(computed_batch = "fn")]` fills a field for all rendered rows with one async call.
- Serializers: `#[serializer(many(writable))]` on a list of keys stores many-to-many links in the row's transaction.
- Serializers: new links are checked against the target's scopes, `"view"` hook and `related_filter`; hooks read them with `WriteCtx::links`.
- Serializers: `#[serializer(validate_in = "fn")]` runs an async body check inside the write's transaction.
- Serializers: `SerializerContext::header`, `query` and `extension` expose the request to `context` methods, never `Authorization` or `Cookie`.
- ORM: `sql::atomic_retry(&pool, RetryOptions::new(3), ..)` reruns an `atomic` block after a deadlock, serialization failure or lock wait.
- ORM: `atomic_retry` runs once inside an open block, and `ExecError::is_transient()` is public.
- ORM: `sql::raw_query_rows` returns typed `SqlValue` cells and column names from raw SQL, also for empty results.
- ORM: `sql::raw_insert_id` returns the new row's id on every backend.
- ORM: `core::funcs::now_plus_secs(n)` uses the database clock for leases; `Dialect::utc_now_plus_secs_sql` gives raw SQL.
- ORM: new `Op::ExactEq` compares text byte for byte, ignoring MySQL collation.
- ORM: `InsertQuery::table_lock_wait(limit)` and `UpdateQuery` bound the wait for a locked table on MySQL and MariaDB.
- ORM: PostgreSQL refuses `table_lock_wait`, and SQLite ignores it.
- Storage: `Storage::list(prefix, after, limit)` pages files on `LocalStorage`, `InMemoryStorage`, `S3Storage` and `AzureBlobStorage`.
- Storage: `ObjectMeta` gains `etag`, `last_modified` and `metadata`; app-written backends report that they cannot list.
- Azure: `AzureConfig::sas(account_url, token, container)` signs every Blob call with a SAS token over `https`; presigned URLs are refused, and `Debug` hides the token.
- Azure: `rustango::azure::AzureCredential` (feature `azure-identity`) gets cached, shared Entra ID tokens, dropped after a 401 with `refused`.
- Azure: `AzureIdentity::from_env()` picks workload or managed identity, and `AzureConfig::with_credential` shares it with storage.
- JWT: `encode_claims` / `decode_claims` sign and verify your own claims struct.
- JWT: `Claims::from_typed` and `Claims::to_typed` do the same for key pairs and JWKS.
- JWT: `jwt::Validation::allow_expired()` accepts expired tokens, still checking signature, algorithm, `nbf`, `iss` and `aud`; off by default.
- HTTP client: `HttpClientBuilder::client_credentials(ClientCredentials::new(..))` signs calls with a cached OAuth2 token, never logged.
- HTTP client: `HttpError::Token` says why there is no token.
- HTTP client: `RetryPolicy::retry_if(..)` picks retries by status and headers; a POST still needs `send_with_retry(true)`.
- HTTP client: `RetryPolicy` takes a random part of up to half off each backoff.
- Cache: `Cache::delete_if` and `Cache::touch_if` atomically delete or extend a key only while it holds the expected value.
- Cache: `DistributedLock` releases with `delete_if`, so a slow holder never frees the next holder's lock.
- Cache: `DistributedLock::acquire(name, ttl, wait)` waits for a taken lock; its error separates timeout, cache outage and `atomic` use.
- Cache: `cache::semaphore::Semaphore` and `CacheScope::semaphore` let at most N holders in across all pods.
- Cache: semaphore permits renew while held, `permit.lost()` says to stop, and a crashed pod's permits expire after `ttl`.
- Cache: `cache::StampedCache` and `CacheScope::stamped` keep values in memory; `invalidate` makes every pod reload after commit.
- Cache: `migrate` creates `rustango_cache` for `DatabaseCache` in the single database and every tenant, never the registry.
- Events: `ClusterEventBus::table` carries `KeyedEventBus` events between processes on any database, through the `rustango_events` table.
- Events: the table is polled each second while someone listens; events are signed, follow `atomic`, and are tenant or app scoped.
- Events: `EventChannel` holds scope, name, capacity and secrets; rows are purged after ten minutes.
- Events: `run-workers` refuses a bus on the tenant registry (`BusError::InRegistry`).
- Events: `manage createeventstable` makes the table without `migrate`.
- MCP: `Cli::mcp_events(McpEvents::new())` notifies an agent's open streams in every process of skill and tool changes, also from `manage grant-skill`; off by default.
- MCP: a second `mcp_events` call with other secrets is an error.
- MCP: `RUSTANGO_MCP_SSE_PER_AGENT_CLUSTER` caps an agent's streams across processes; per-process caps apply while the cache is down.
- MCP: `tenancy::add_skill_tools` adds only missing tools to a skill, all or none, and tells open streams.
- Workers: `run-workers --probe-addr <addr>` (or `RUSTANGO_PROBE_ADDR`, `[workers] probe_addr`) serves `/health` and `/ready`; off by default.
- Workers: `/health` fails when the main loop or tenant job supervisor stops turning, and `HealthRouter::live_check` adds your own check.
- Workers: `run-workers` refuses a shared `DatabaseCache` in the registry's database.
- CLI: `--all-tenants` runs an app or crate command once per active tenant, beside `--tenant <slug>`. See UPGRADING.md.
- CLI: under `--all-tenants` a failing tenant does not stop the others; the command then fails and names each.
- CLI: `manage::ArgSpec` parses switches, options and positionals for app commands, refuses unknown flags and prints `--help` usage.
- CLI: built-in verbs accept `--flag=value`.
- Tenants: `Cli::tenant_tasks(|pools| ..)` gives background tasks a `TenantPoolsHandle` (`for_each_tenant`, `with_tenant`, `active_tenants`).
- Tenants: `CommandContext::tenant_pools` gives app commands the same handle.
- Tenants: `Cli::on_tenant_migrated(|tenant| ..)` runs after each tenant's successful migrations and on every later run, so make it repeatable.
- Tenants: a failing `on_tenant_migrated` hook fails that tenant with `TenancyError::MigratedHook`; others continue.
- Metrics: `MetricsRegistry::gauge(name, labels)` adds a gauge with `set`, `inc` and `dec` to `/metrics`.
- Mail: `[mail] allow_recipients` limits recipients; any other To, Cc or Bcc refuses the message with `MailError::RecipientNotAllowed`.
- Mail: `allow_recipients = []` refuses all mail, unset means no limit, and `RecipientAllowList` covers your own mailer.
- Prune: `prune --batch <N>` and `PruneOptions::with_batch` delete in committed batches; Ctrl-C or SIGTERM stops after the current one.
- Prune: `prune_each_batch` calls you after each batch.
- Admin: custom views render inside the admin frame via `AdminViewCtx::from_extensions`, then `render(AdminPage)` and `holds(table, codename)`.
- Admin: `AdminHtml` escapes text and takes markup only through `trusted`.
- Admin: `#[rustango(access = "own_pages")]` closes a table's generic admin pages, ViewSets and template views, superusers included.
- Admin: with `own_pages`, registered custom views may take the generic paths, and permission codenames work as before.
- Admin: `AdminViewCtx` tells custom views about read-only tables, audit access and tenant context; `TenantJobs::on` takes it.
- Library chains: `Library::sync_on` writes only the marker without engine v2 (MariaDB) and sets `SyncReport::server_v1_only`.
- Testing: `testkit::secrets::password(label)` and `key(label)` give random test secrets, stable per label within a run.
- Testing: `QueryCounter::transactions()` counts transactions a test began.
- Docs: the crate ships a card per feature in `agents/`, indexed by `llms.txt`.

### Changed

- Jobs: a dead job keeps `max_attempts`, and a new `budget` column lets every retry give the original number of runs.
- Jobs: `purge_failed_jobs` deletes by key in batches of 500, so it no longer deadlocks with a retry on MySQL.
- Jobs: a tenant with a busy job gate is polled every 50 ms, growing to half a second.
- Jobs: a dead worker's limit seat in a queue no other process runs is freed after at least five minutes.
- PostgreSQL: boot indexes on non-empty tables are built `CONCURRENTLY`, one boot at a time, and invalid ones are rebuilt.
- Storage: S3 and Azure errors from failed requests no longer contain the request URL, which can carry a signature or SAS token.
- Azure: tokens living five minutes or less are cached, and concurrent 401s share one new token.
- Azure: a managed identity token request never goes through a proxy.
- Azure: a managed identity token URL must be `https`, or `http` to a loopback or link-local address.
- ORM: a dropped `DbTx` is rolled back and its connection kept, so in-memory or attached SQLite databases survive.
- ORM: a failed rollback, or a commit or rollback cut off mid-exchange, still closes the connection.
- Tenants: pools never create a missing SQLite file, even with `mode=rwc`; a purged tenant gets `TenancyError::DatabaseMissing`.
- Tenants: provisioning and registered tenant migration runs still create the SQLite file.
- Tenants: `dbmigrate` reads and the console connection test no longer create SQLite files.
- Tenants: `status` and `check --drift` report `database file missing`, and `apply --plan` still lists what a new file would get.
- Events: `PgEventBus` is an alias of `ClusterEventBus`, and `BusError` exists without the `postgres` feature.
- Server: shutdown waits up to five seconds for locks and permits from streams and jobs, freeing MCP cluster seats at once.
- Cache: `DatabaseCache` purges expired rows in expiry order, without sorting the whole backlog.
- MCP: `grant_skill` and `revoke_skill` run in one transaction and notify after commit.
- Mail: addresses may hold non-ASCII letters or symbols before the `@`; non-ASCII spaces and control characters are refused.
- Requests: JSON over 64 MiB (form field, MCP message), 1 MiB (provisioning webhook) or 4 KiB (geometry) is refused before parsing.
- Requests: body limits you set still apply first.

### Fixed

- `dumpdata` works on a single database built with the `tenancy` feature, skipping framework tables the app never makes.
- Scaffold: `cargo rustango new --features` offers `azure-identity`.
- Scaffold: `Dockerfile.dev` no longer runs as root; older projects copying it need `docker compose down` and new `cargo-*` volumes once.
- Examples: `tenant_user_extension` builds on SQLite and MySQL.
- Serializers: a `Serializer` with a `TextEnum` field or no required field compiles with the `openapi` feature.
- Admin: narrow screens no longer show a stray line in the Details card or an empty gap in lists.
- Admin: narrow-screen list values line up.
- Admin: forms are no longer 8 px wider than the desktop window.
- Admin: the sidebar shows `verbose_name_plural`, else `verbose_name`, not the Rust struct name.
- Admin: custom views in a tenant's admin get `Extension<TenantJobs>`.
- JWT: a token with `nbf` is refused while the system clock cannot be read, even with `allow_no_exp`.
- Migrations: engine v2 fills each tenant's content types and permission codenames, and `seed-permissions` adds missing content types.
- Migrations: `dbmigrate make` handles a model adding a foreign key to another column of an already referenced framework table.
- Migrations: engine v1 on PostgreSQL and SQLite fails on a taken index name instead of skipping the index.
- Jobs: a job with no handler is handed back at once, with no attempt spent, for other workers.
- Jobs: `TenantJobs` runs delayed jobs when due, without jitter lateness.
- Jobs: a failed job-ending write is retried for up to 2 s, so finished jobs do not run twice.

### Performance

- Tenants: `Tenant` and `TenantScope` from a cached pool no longer allocate for pool opening, in `postgres` builds.
- ORM: typed fetches decode columns by position, about 2x faster row decode on PostgreSQL and 1.8x on MySQL.
- ORM: projections, raw SQL and wrapped selects still decode by name.
- ORM: pool and pooled-connection queries read driver rows directly, without a second stream.
- MySQL: migration catalog lookups for one table read only that table.

## [0.97.2] — 2026-12-19

### Fixed

- `dbmigrate make` and `make --check` work after `dbmigrate adopt` with foreign keys to framework tables such as `rustango_users`.

### Performance

- Auth: a signed-in request reads session and revocation generation in one statement; `DatabaseCache::get_many` is one statement.
- SQLite memory statistics are off on every rustango SQLite pool, also ones opened before `configure_pools`.
- The `Cli` middleware stack makes 51 fewer allocations per request and uses about 10% less CPU.

## [0.97.1] — 2026-12-18

### Changed

- Migrations: engine v1 on PostgreSQL drops referenced tables with `CASCADE`, silently losing a project foreign key; use engine v2 or drop it first.

## [0.97.0] — 2026-12-18

### Breaking changes

What to change in your app is in [UPGRADING.md](UPGRADING.md).

- rustango has its own connection pool: `sql::DbPool`, `PgPool`, `MySqlPool`, `SqlitePool`, `*PoolOptions`, `DbConn` and `DbTx`.
- Pool: connections return without sqlx's release ping; cancelled queries and dropped open transactions close them.
- Pool: a connection dropped between rows is pinged to drain it, then kept.
- `ApiError` fields are private; use `status()`, `code()`, `message()` and `details()`.
- `Expr::JsonPath` and `funcs::json_path` take a `JsonAs` instead of `as_text: bool`; `String`, `Number` and `Bool` type comparisons.
- PostgreSQL JSON path keys are now inlined, so expression indexes on the same path match.
- The prod tier refuses per-process account lockout, in-memory JWT revocation or impersonation stores, and `console`/`memory` mailers given to `Cli`.
- Unknown paths and wrong methods answer with an error body, keeping `Allow` on 405.
- Panic 500s, auth-gate refusals, IP filter 403s and admin Basic-auth 401s are JSON.
- SQLite pools under WAL commit with `synchronous = NORMAL`; skipping the per-commit `fsync`; override with `[database] sqlite_synchronous` / `RUSTANGO_DB_SQLITE_SYNCHRONOUS`.

### Added

- Workers: `manage run-workers` runs `Cli::jobs`, `Cli::tenant_jobs` and the scheduler without HTTP, single-database or tenancy.
- Workers: it waits for migrations, never applies them, never writes the registry, and logs a heartbeat on `rustango::workers`.
- Workers: SIGTERM stops the scheduler, then queues, then runs `on_shutdown`; nothing registered gives `WorkersError::NothingToRun`.
- Jobs: `Cli::jobs(|init| ..)` builds the job queue after boot migration; `runserver` starts it and gives handlers `Extension<Arc<Q>>`.
- Jobs: `JobsInit` hands over pool, mailer, settings and tier; errors are `JobsInitError`.
- Jobs: under tenancy `Cli::jobs` and `Cli::scheduler` are refused (`JobsUnderTenancy`, `SchedulerUnderTenancy`); use `Cli::tenant_jobs`.
- Jobs: `const PAYLOAD: PayloadCodec = PayloadCodec::Sealed` encrypts payloads under `RUSTANGO_SECRET_KEY`; queued emails are sealed.
- Jobs: `reseal-jobs` re-seals after key rotation, and `check --deploy` warns while rows need the old key.
- Scheduler: `Cli::scheduler(|init| ..)` registers a `Scheduler` for `runserver` and `run-workers`; `run-server --no-scheduler` leaves it off.
- Mail: `Cli::mailer`, else `[mail] backend`, gives one mailer per process, as `Extension<BoxedMailer>` and to `Cli::jobs`.
- Mail: `env::Tier` names the deployment tier, and `Mailer::is_process_local` marks in-process mailers.
- Mail: `batteries` includes `email-smtp`, so `[mail] backend = "smtp"` works in scaffolded apps.
- ViewSet: `ViewSet::strict_bodies(true)` answers 400 naming unknown or read-only top-level keys; off by default.
- Errors: `Cli::error_format`, `AppBuilder::error_format`, `server::Builder::error_format` or `[errors] format` set one framework error format.
- Errors: formats are `Rustango` (default), RFC 7807 `ProblemDetails` or a custom `ErrorRenderer`; app responses and fallbacks pass through.
- HTTP: `rustango::http::{Json, Form, Query, Path}` reject in the error format; `ErrorFormatRouterExt::error_format` mounts it on your router.
- HTTP: `rustango::http::Json` is also a response; a serialize error is a 500 in the error format.
- ORM: JSON key-path lookups such as `filter("data__user__age__gte", 18)` are typed by value, with identical missing-key answers across backends.
- ORM: `ViewSet::filter_json_paths` and `ListView::filter_json_paths` open listed JSON paths to query strings.
- ORM: JSON rows read PostgreSQL `timestamp` as UTC and MySQL unsigned integers in the field's type, not `null`.
- ORM: `sql::SqliteSynchronous` and `sql::SqliteCheckpoint` set `synchronous` and WAL checkpointing through `PoolTuning`.
- Admin: `admin-staff` gives non-superuser logins limited by roles and per-user permissions in four tables (`rustango_admin_staff`).
- Admin: `admin-staff` seeds a managed `staff` role; a denial beats every role.
- Admin: `Builder::console_access` picks who signs in, and `Builder::staff_tables` opens admin-only tables to staff.
- Admin: new commands `create-admin-role`, `grant-admin-role`, `revoke-admin-role`, `list-admin-roles` and `create-admin --role`.
- Permissions: `PermissionSource`, `set_grant_source` and `Cli::with_grant_source` take tenant users' codenames from app tables.
- Permissions: `GrantSource::replace` or `GrantSource::alongside` picks the mode; superuser stays on the user row and framework denials win.
- Permissions: `clear-builtin-grants [<tenant>]` and `permissions::clear_builtin_grants` empty framework grant tables under `replace`.
- Permissions: `check --deploy` names each tenant or database that still holds grant rows.
- Permissions: under `alongside` a grantor may grant what its source grants it.
- Permissions: `TwoTenants::assert_source_is_tenant_scoped` tests a source.
- Permissions: `PermissionSourceError` wraps non-SQL source failures as `TenancyError::PermissionSource`.
- Permissions: under `replace`, admin grant pages and 403s point to the app's permission source.
- Permissions: `Actor::AdminUser` names a bare-admin session to object-permission hooks.
- Permissions: `GrantRefusal::UnknownCodename` refuses unknown codenames, and permission forms offer a picker.
- JWT: `[auth.jwt] issuer` and `audience` are written to every token, and other `iss` or `aud` values are refused.
- JWT: `auth_routes::Config::issuer` / `audience` and `JwtLifecycle` / `JwtBackend` `with_issuer` / `with_audience` set them too.
- JWT: `iss` and `aud` are reserved claim names; empty `with_issuer` / `with_audience` sets no value.
- Migrations: `GRANT ALL PRIVILEGES ON *.*` counts as `SUPER` for engine v2's `MV2-E038` check.
- Migrations: `MV2-E038` checks every statement of a raw MySQL `up`.
- `rustango::async_trait` is re-exported, so implementing `PermissionSource` or `Cache` needs no `async-trait` dependency.
- Runtime models: `dyn_models` (in `batteries`): `DynModel` reflects or checks a table against `DynModelSpec` and runs the ORM.
- Runtime models: `DynQuerySet`, `DynRow`, typed JSON writes and `viewset`; REST writes refuse unknown keys and send fractional decimals as strings.
- Runtime models: `DynRouter` serves tables a resolver allows (`DynTables`, `DynSpecs`), checking `DynAccess` first, with one 404.
- Runtime models: schema-mode tenants are always schema-qualified, and every call checks its pool.
- Views: `CreateView`, `UpdateView` and `DeleteView` accept a `register_url!` name in `success_url`, filling `{id}`, `{pk}` or `{field}`.
- Views: an unknown `success_url` name refuses to mount.

### Changed

- Permissions: `user_permissions` and the admin user panel list codenames in byte order on every backend.
- Permissions: under `GrantSource::replace`, grant writers, grant tables and role verbs refuse with `GrantRefusal::ManagedElsewhere`.
- Permissions: under `replace`, SSO role settings (`allowed_roles` included) and role landing rules are refused on save and skipped.
- Permissions: under `replace`, `check --deploy` reports those settings, and `user_roles` and `user_roles_qs` return no roles.
- Admin: a failed permission read in the tenant admin answers 503, not 500.
- Admin: a write a scoped user may not make answers 403 naming `{table}.{action}`.
- Admin: viewing a served table without permission answers 403 naming `{table}.view`; `AdminError::MissingPermission` is new.
- Admin: unserved tables, admin-only tables other than grant tables and models without permissions stay 404.
- Admin: a refused bare-admin sign-in gets no session, and the login form says why.
- Admin: the bare admin login page shows a message for `?sso_error=`.
- Admin: `ConsoleAccess` lives at `admin::access`, still re-exported at `tenancy::admin`, with `ACCESS_ADMIN_CODENAME`.
- Admin: the 403 page names the missing permission or says only superusers may enter.
- SQLite: memory statistics are off by default, set at boot by `configure_pools`; `sqlite_memory_stats` keeps them.
- SQLite: file pools checkpoint WAL on their own connection (`sqlite_checkpoint_ms`, `0` = off) and set `journal_size_limit`.
- SQLite: passive checkpoints run every second above 4 MB, truncating above 64 MB.
- SQLite: tenant pools use WAL, `synchronous` and checkpoint options like the registry pool.
- SQLite: a double-quoted unknown column now fails with `no such column`; quote strings with single quotes. See UPGRADING.md.
- `inspectdb` uses the reflected-model type map: MySQL `enum` is `String`, `tinyint unsigned` is `i16`.
- `inspectdb` refuses PostgreSQL domains and enums with a TODO, and reads SQLite declared names before affinity.
- Scaffold: new projects and examples use mimalloc through a `mimalloc` feature, on by default.

### Fixed

- MySQL: m2m `set` no longer fails with a duplicate key when a concurrent `add` commits the same link.
- Jobs: a job queued in a block on another pool wakes its worker after that pool's block commits.
- Migrations: `Builder::ledger` refuses only engine v1 table names; engine v2 names are checked at ledger creation.
- Migrations: projects whose files decide the engine no longer read `config/` for it.
- Tenants: adopt and generation bumps store derived login URLs without passwords, and `ensure-tenant-roles` and `--adopt` strip stored ones.
- Tenants: `--server` create and its dry run derive the login from `TenantPools::login_secrets`.
- Tenants: `ensure-tenant-roles` and `--adopt` refuse when another tenant cannot be read, and read each tenant once.
- Migrations: engine v2 refuses a pending MySQL trigger or function (`MV2-E038`) up front, with the fix, instead of error 1419.
- PostgreSQL: integer `IN` lists bind as one `bigint[]`, fixing "binary data has array element type".
- SQLite: a table rebuild dropping an indexed column no longer recreates that index.
- SQLite: a migrate run keeps its beat file fresh, so booting apps wait instead of reporting it hung.

### Security

- `ConsoleAccess::AnyActiveUser` on a session-auth admin panics at `build()` on the prod tier.
- Admin: a request reaching a handler without its gate's grant acts as nobody to object-permission hooks.

### Performance

- Faster request path: lazy thread-local CSP nonce, security headers parsed at mount, and no boxed futures in security layers.
- Server routes are built once, access log and request span are plain tower services, and `Shutdown` is one reference count.

## [0.96.0] — 2026-12-16

### Breaking changes

What to change in your app is in [UPGRADING.md](UPGRADING.md).

- Jobs: `JobQueue` is split into `JobRegistry` (`register`, `register_with`) and `JobSink` (`dispatch`, `enqueue`, `dispatch_at`, `cancel`).
- Jobs: `JobQueue` keeps `start`, `shutdown` and `pending_count`; email and webhook job helpers take the narrower trait.
- Jobs: `register_with` closures receive the run's `JobCtx`: `|job: T, ctx: JobCtx|`.
- Auth: `tenancy::authenticate_user` takes the `TenantSlug` and returns `Authenticated`.
- Auth: TOTP users come back as `NeedsCode`, and wrong codes count toward the tenant login lock.
- Auth: HTTP Basic refuses users with a confirmed two-factor device, and confirming a device ends their other sessions.
- Tenants: PostgreSQL `28000` is `ConnectFault::LoginNotAllowed`, not `AuthFailed`; only wrong passwords fall back to the previous secret.
- Migrations: v2 refuses PostgreSQL before 11 and MySQL before 8.0.16.
- Admin: the stylesheet is `<static_url>/theme.css`, with fonts under `<static_url>/fonts/`.

### Added

- SSO: signals `sso_signed_up` and `sso_signed_in` (`auth::sso::signals`) fire after commit; `set_signal_claims` picks their claims.
- SSO: `auth::sso::hooks::set_pre_sign_up` can veto a sign-up in its transaction, as `Refusal::SignupHook`; `AdmitRequest::tenant` names the tenant.
- SSO: `signup_approval = required` holds new accounts inactive, without roles, until a holder of `sso.approve_signup` decides.
- SSO: approve or reject on the "Pending sign-ups" page; signal `sso_signup_decided` fires.
- SSO: provider rows list their sign-in pages in `pages` on `SsoProvider` and `SharedSsoProvider`; empty means every page.
- SSO: `SsoSharedOverride.pages` narrows pages per tenant; pages are `LoginPage`s: `TENANT_ADMIN`, `MEMBER`, `ADMIN` or `LoginPage::new`.
- SSO: engine v2 ships the page columns as three new system apps.
- SSO: `tenancy::sso::list_providers` returns a tenant's `ProviderButton`s, and `resolve_provider` one provider with its policy.
- SSO: `MemberAuthConfig` gains `page`, `shared_providers` (default off), `on_sign_in` (`OnSignIn`, `SsoSignIn`) and `error_url`.
- SSO: `error_url` receives `?sso_error=<code>`, and `SsoFailure` is public.
- SSO: `SsoSignIn::redirect_with_code` and `tenancy::sso_handoff::redeem_app_code` pass a single-use signed code to your frontend.
- SSO: the app code is in the URL fragment and bound to tenant, page and browser; redeem rechecks provider and user.
- SSO: `JwtAuth` serves `POST {prefix}/sso/redeem`, trading the code for a login pair (`Config::sso_page`, default `member`).
- SSO: `member_sso_router` serves `{login}/providers` as JSON for your own sign-in screen.
- SSO: a shared provider with `central_callback` signs every tenant in through one host, so the IdP lists one redirect URI.
- SSO: set the host with `[tenancy] sso_central_host` / `RUSTANGO_SSO_CENTRAL_HOST`; it hands back via `{login}/sso/{slug}/handoff`.
- SSO: no tenant may claim the central host, and boot refuses it on the apex or without `Secure` cookies outside dev.
- Auth: tenant users get two-factor sign-in (`totp`), enrolled at `RouteConfig::account_totp_url` (`[routes] account_totp_url`, `/account/totp`).
- Auth: password and SSO console sign-ins then ask a code at `{login_url}/totp`; JWT login takes `totp_code`.
- Auth: TOTP devices are sealed under `RUSTANGO_SECRET_KEY` in each tenant's `rustango_user_totp` (`rustango_tenancy_user_totp`).
- Auth: `reset-user-totp` and `tenancy::reset_user_totp` remove a device, and `reseal-tenant-secrets` covers them.
- Auth: `ConsoleAccess` is `AccessAdmin` (default), `SuperusersOnly` or `AnyActiveUser`, via `TenantAdminBuilder::console_access` or `server::Builder::admin_console_access`.
- Auth: a sign-in landing on the tenant admin without access gets no session and the tenant's `access_denied_message`.
- Auth: refusals report `AuthFailureReason::NoAccess` and SSO audit rule `console_access`; app-page sign-ins keep their session.
- Auth: `check --deploy` warns when a sign-up provider grants no `auth.access_admin` and no role map or landing rule redirects.
- Auth: `User` and `AdminUser` have `joined_at`, set on insert, never rewritten by `save`; read with `joined()`.
- Auth: keep `joined_at` on trusted imports with `with_joined_at`; `Account::joined_at` / `with_joined_at` carry it.
- Auth: `check --deploy` counts SSO links older than their account.
- Tenants: `tenancy::logins` adds `LoginDeriver`, `LoginScope`, `LoginGeneration`, `TenantLogin`, `TenantUrl` and `LoginError` (`TenancyError::Login`).
- Tenants: database-scope logins hash the server, and `TenantUrl` refuses query keys that reroute login (`user`, `dbname`, `host`).
- Tenants: `TenantPools::login_secrets(LoginDeriver)` works on every backend, and schema roles derive from `login_generation`.
- Tenants: `Org.login_generation` (default 0) rotates one tenant's login password; other pods rebuild its pools.
- Tenants: `login_generation` is read-only in the admin and operator console.
- Tenants: database tenants naming their `rgo_t_` login get the password filled in; the secret is read only for them.
- Tenants: a refused password falls back to `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS`.
- Tenants: a missing login is `LoginError::NotEnsured`, and a mismatched one `LoginError::RecordMismatch`.
- Tenants: `ensure-tenant-roles` covers database tenants on every backend, with `--tenant`, `--rotate`, `--discard-old` and `--rotate-generation`.
- Tenants: `ensure-tenant-roles --check` is read-only, tests each login and exits non-zero while a tenant is not isolated.
- Tenants: `--adopt` moves shared or pre-0.96 tenants to derived logins without downtime; rerun a stopped adopt to finish it.
- Tenants: adopt and generation runs are recorded as `RunKind::AdoptLogin` and `RunKind::RotateLogin`; `rotate_password` rows read as `RotatePassword`.
- Tenants: `ConnectFault::LoginNotAllowed` means the server allows the login from nowhere here (PostgreSQL `28000`, MySQL `1130`).
- Tenants: `TenantDbError::Busy` and `TenantDbError::LeftClosed` report a busy database drop, or new sessions left refused.
- Tenants: `PrivilegeReport::version_gate` names why a server version refuses tenant databases (PostgreSQL before 15).
- Tenants: `TenantScope::registry` / `TenantScope::session_secret` give library crates the registry pool and session key.
- Jobs: `jobs::TenantJobs` runs workers for every active tenant under one per-process budget, on each tenant's pool.
- Jobs: start it with `Cli::tenant_jobs`, `server::Builder::tenant_jobs` or `TenantJobs::start`; dispatch with `jobs.on(&tenant)` or `jobs.for_org(&org, &pools)`.
- Jobs: `JobCtx::tenant` and `JobDeadLetter::tenant` name the job's tenant.
- ORM: `m2m(..., through = PostTag)` uses a through model, checked at compile time for cascades, a unique link key and fillable columns.
- Admin: dark sidebar with model filter, breadcrumb top bar, header actions, split sign-in page, self-hosted fonts and inline icons.
- Admin: `styles/tokens.css` and `styles/theme.css` theme every built-in page; a test refuses `<style>`, `style=` or stray colour literals.
- Admin: the default palette is dark blue with light blue surfaces; `admin::Builder::primary_color` and `[brand] primary_color` tint it.
- Admin: `[theme] css`, `admin::Builder::theme_css` and `rustango::theme::set_css` load a project stylesheet on built-in pages.
- Admin: a toast confirms create, save, delete and bulk actions.
- Admin: confirmations open a `<dialog>`.
- Admin: the sign-in page lists configured facts, never the version; the home page shows it after sign-in.
- Admin: changelists have a sticky top bar, filter chips, bulk bar, numbered pages and phone cards.
- Admin: change forms have a field grid, switches, error summary, Details panel and sticky save bar.
- Admin: inline formsets are cards, and the detail page gets the side panel.
- Admin: home shows project models first as tiles, framework tables folded, and a "This instance" card.
- Admin: a mounted admin redirects `/admin/` to `/admin` with a 308, keeping the query.
- Admin: `admin::Builder::count_cap(n)` (default 10 000) limits list and audit total counts.
- Library chains: a library's sync command writes its engine v2 files and `library.marker` into `<app>/migrations/` (`migrate::library::Library`, `register_library!`).
- Library chains: `make`, `squash`, `rebase` and `merge` refuse a library folder, and loads refuse files differing from the marker.
- Library chains: `make` and `check` refuse to create a linked library's tables before its sync command runs.
- Library chains: project changes to a library table are refused, and `adopt` leaves library tables alone.
- Migrations: `ProjectEngine::of_project` and `migrate::project_root_of` are public.
- Testing: `testkit::two_tenants::TwoTenants` and `two_tenants_test!` give two migrated tenants for cross-tenant tests.
- Testing: `ScratchDb` moved into `testkit::matrix`.
- Testing: `Tenant::for_test_pools` builds a test `Tenant` on every backend, and `testkit::matrix::Needs` skips unsupported servers.

### Changed

- Jobs: with `jobs-postgres`, `migrate` and `dbmigrate apply` create and update `rustango_jobs` and `rustango_jobs_failed`, per tenant under tenancy.
- Auth: `require_access_admin(bool)` and `admin_require_access_admin(bool)` remain: `true` is `AccessAdmin`, `false` `AnyActiveUser`.
- SSO: `tenancy::sso` is public and builds with `tenancy` + `sso`, not `admin-sso`.
- SSO: shared providers on member pages link accounts by email only with a tenant override row.
- SSO: the tenant admin login lists no providers when either provider table cannot be read.
- Tenants: `create-tenant --server` and console, API and webhook creates use a derived login with no password in the URL.
- Tenants: a PostgreSQL or MySQL `url_template` without a user logs in as the tenant's derived login.
- Tenants: `Pool::connect_admin` connections log no statements, since login SQL carries passwords.
- Tenants: while `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` is set, derived-login pools rebuild after `org_change_settles_within`.
- Tenants: with a separate migrator, PUBLIC's TEMP and `public` CREATE are revoked where allowed.
- Tenants: a schema tenant role or PUBLIC that can still create is refused as `LoginError::CanCreate`, with the revokes to run.
- Tenants: schema role setup uses the login service under the role's lock, granting schema `USAGE` last.
- Tenants: setup refuses over-privileged roles, takes back grants on other tenants' schemas and works with one-connection registry pools.
- Tenants: login DDL and grants moved from `Dialect` to per-server emitters; MySQL grants spell `_` as `partial_revokes` reads it.
- Tenants: with a separate migrator, a shared app login hands over only its tenant database objects, one by one.
- Tenants: `REASSIGN OWNED` runs only for a tenant's derived login.
- Tenants: purge drops a tenant's login, refusing while it owns objects elsewhere.
- Tenants: derived-login tenant databases are dropped by the saved server's admin; MySQL revokes all grants on dropped siblings.
- Tenants: a reclaimed interrupted create drops the login its record names.
- ORM: M2M and `generic_m2m` `set` delete only removed links and insert only new ones.
- ORM: `add` and `set` stamp `auto_now*` and `default_uuid_v7` through-model columns.
- ORM: `truncate` empties a `schema = "…"` model's own table and refuses shared schema aliases; `truncate_cascade` still refuses it.
- Migrations: engine v1 `makemigrations` indexes new uncovered foreign keys (`<table>_<column>_idx`); existing ones are unchanged.
- Migrations: `dbmigrate make` lists models read by app and warns about apps with none registered.
- Migrations: v2 `make --fill` on PostgreSQL and MySQL keeps the value as a new NOT NULL column's default until contract.
- Migrations: values unusable as a default on every backend are refused; `--no-split` fills in one step.
- Migrations: a fill on a nullable or defaulted column stays one file with a temporary default.
- Migrations: `status` shows a pending contract file's expand age, and `check --drift` notes the temporary default.
- Migrations: MySQL drops or sets literal defaults without rebuilding the table.
- Migrations: ledger rows of libraries or framework apps without files in this build warn instead of blocking.
- Migrations: v2 `make` maps `'{}'::jsonb` / `'[]'::jsonb` defaults to `portable_default` when needed.
- Migrations: `[migrate] engine = "v2"` in `config/` makes a project with no migration files an engine v2 project.
- Migrations: a debug-build fleet `dbmigrate` needs about 1.25 MiB of stack.
- Admin: every page has `<meta name="viewport">`.
- Admin: the 403 and table-not-migrated pages use the new layout.
- Admin: past the count cap, lists show "10,000+ rows", no last page and countless facets.

### Fixed

- MySQL: m2m `set` no longer fails with a duplicate key when a concurrent `add` commits the same link.
- Jobs: a job queued in a block on another pool wakes its worker after that pool's block commits.
- Jobs: MySQL claims run at READ COMMITTED, so gap locks no longer hold up dispatch inserts.
- Jobs: the tenant's schema-alias names override those stored on a job.
- Tenants: `with_tenant`, `for_each_tenant` and job workers refuse tenants parked by a failed migration in any binary.
- Tenants: `with_tenant` and `for_each_tenant` no longer evict busy tenants' request pools on large sweeps.
- Tenants: adopt and generation bumps store derived login URLs without passwords, and `ensure-tenant-roles` and `--adopt` strip stored ones.
- Tenants: `--server` create and its dry run derive the login from `TenantPools::login_secrets`.
- Tenants: `ensure-tenant-roles` and `--adopt` refuse when another tenant cannot be read, and read each tenant once.
- Tenants: `migrate-tenant-storage --dry-run` checks the source login again, without connecting.
- Tenants: PostgreSQL purge refuses new connections before ending sessions, so reconnects no longer break the drop.
- Tenants: schema roles can use tables a second (`[migrate]`) login creates, including sibling schemas; ledgers stay read-only.
- Tenants: creating a tenant refuses a sibling name matching another tenant's off-pattern database.
- Tenants: a fleet migrate skips URL lookups for database tenants whose schema-alias names are all claimed.
- Permissions: one classifier handles permission faults (PostgreSQL 42501, MySQL 1044/1142/1143/1227/1410, SQLite PERM/READONLY/AUTH).
- Permissions: a MySQL tenant login without job-table rights is `denied`, not `not_migrated`, with the right fix logged.
- SSO: the tenant admin sidebar links "Pending sign-ups" for users who may decide them.
- SSO: `JwtAuth`'s `POST /sso/redeem` requires `totp_code` (`RedeemInput`) from enrolled users; a bad code keeps the app code.
- SSO: the central host start clears older flow cookies and is refused once the client's SSO limit is spent.
- SSO: console refusals at the code step or after central sign-in get the callback's audit and notice.
- SSO: the stale-link check reads `joined_at`, not `created_at`; `loaddata` without `joined_at` copies `created_at`.
- Migrations: expression defaults such as `CURRENT_TIMESTAMP(6)` in default-only `alter_column` now apply on MySQL.
- Migrations: auto-created m2m junction tables mapped to models are refused by both engines, with the fix.
- Migrations: engine v1 refuses, rather than drops, a junction with rows becoming a model's table or back.
- Migrations: `make --rebase --app <app>` checks the alias ledger and only the file's app rows.
- Migrations: drift checks compare PostgreSQL `timestamp(N)` / `time(N)` correctly and see case-only MySQL enum changes.
- Migrations: the MySQL catalog reader skips views; it and `inspectdb` count MariaDB system-versioned tables as tables.
- Migrations: engine v1 records partial rollback failures and refuses reruns (`MigrateError::RollbackUnfinished`), also non-atomic first operations.
- Migrations: `manage migrate` returns typed `PartiallyApplied` / `Unfinished`.
- Migrations: engine v2 `adopt` refuses databases with an unfinished engine v1 migration or rollback.
- Migrations: ledger names whose marker or engine v2 tables exceed 63 bytes are refused.
- ORM: audited `schema = "…"` model `truncate` / `truncate_cascade` no longer empties the same-named default-database table.
- Boot: `ensure_table` helpers create only missing indexes, so boot no longer queues behind open writes on PostgreSQL.
- Admin: `min`/`max` errors read as words, not `Some(..)`.
- Admin: home and list Add links follow the add permission and `add` hook.
- Admin: lists past the count cap no longer fail on PostgreSQL with an active FK facet value beyond those shown.
- Admin: nine undefined CSS variables are now defined, fixing black login button text on the brand colour.
- Admin: required fields are no longer red before typing.
- Error pages: `[brand] primary_color` no longer needs the `tenancy` feature.

### Removed

- `rotate-tenant-password` is removed; use `ensure-tenant-roles --adopt`, then `--rotate-generation`.
- `server_tenant::rotate_tenant_password`, `rotate_password_recorded`, `rotate_password_in_run` and `TenantProvisioner::rotate_password_in_run` are removed.
- The console's "Rotate database password" button is removed, since tenant passwords are derived.

## [0.95.0] — 2026-12-12

The last release that breaks the API before 1.0.0; see UPGRADING.md. Thanks to [Aleksandr Pastukhanov](https://github.com/apastukhanov), who led migrations engine v2.

### Breaking changes

What to change in your app is in [UPGRADING.md](UPGRADING.md).

- Upgrade step: after `migrate`, adopt each role that seeds or SSO maps name with `manage adopt-role <tenant> <name>`, or tick Managed.
- ORM: every DB call in `rustango::sql` takes the pool, transaction or executor last, including `save_if` / `save_if_on`.
- ORM: `save_if` returns `SaveIf::Saved` or `SaveIf::Stale` instead of a row count.
- ORM: `_pool` suffix is removed from `bulk_upsert`, `bulk_insert_or_ignore`, `fetch_with_prefetch`, `UpdateBuilder::execute`, `ForeignKey::get` and `check_unique_together`.
- ORM: `check_unique_together` now works on any reusable executor.
- ORM: in `orm::audit` / `orm::fixtures`, `_pool` is removed from `ensure_table`, `fetch_for_entity`, `cleanup_older_than`, `cleanup_keep_last_n`, `load_into` and `load_all`.
- API: permission, agent and key functions, the migrate runner, `i18n::db` and `PgJobQueue` drop the `_pool` suffix.
- API: `tenancy::{authenticate_user, authenticate_operator, ensure_api_keys_table}`, `forms::PreparedSave::commit` and `BackendKind::of` drop the `_pool` suffix.
- Jobs: `PgJobQueue` Postgres-typed twins are gone; each remaining name takes any pool.
- ORM: `QuerySet::explain_on(options, executor)` takes the executor last.
- ORM: `fetch_with_prefetch_related_on` is the executor form of `fetch_with_prefetch_related`.
- ORM: `lock_for_update`, `in_random_order`, `take`, `skip` and `replace_order_by` are removed.
- ORM: use `select_for_update`, `order_random`, `limit`, `offset` and `reorder`; `docs/stability.md` lists the pairs kept on purpose.
- ORM: `ForeignKey<T, K, On>` is a struct with private fields: `new`, `key`, `into_key`, `is_loaded`, `value`, `into_value`, `get`, `get_on`, `from_parent`.
- ORM: the `Unloaded` / `Loaded` variants, `unloaded`, `loaded`, `pk` and `pk_ref` are removed.
- ORM: `ForeignKey` equality and hashing compare the key only, loaded or not.
- ORM: a FK to a non-PK column is typed `ForeignKey<Country, String, rustango::col!(Country::code)>`.
- ORM: `on = "…"` on a `ForeignKey` field is a compile error, as is a key type unlike the target column's.
- ORM: `col!` names only a `primary_key` or `unique` field, and `FkTarget` is sealed.
- ORM: `from_parent` returns `UnsavedRow`, which names the missing column.
- ORM: `ForeignKey::get` no longer guesses the target column, so two FKs to one model on different columns both load.
- ORM: `ExecError::AmbiguousForeignKeyTarget` is removed.
- ORM: model shortcuts such as `find`, `all`, `count` and `upsert` moved to prelude traits `ModelShortcuts`, `PkShortcuts` and `SoftDeleteShortcuts`.
- ORM: `refresh_from_db` and `bulk_insert` are trait shortcuts too; fields or user methods may now use shortcut names.
- ORM: only `objects`, `insert`, `save`, `save_if`, `delete` and their `_on` / `_tx` forms stay inherent; same-named fields are compile errors.
- ORM: the generic FK accessor `{name}_pool(&pool)` is now `{name}(&pool)`.
- ORM: `bulk_insert` and `insert_or_ignore` take `&mut` on every model.
- ORM: `#[rustango(soft_delete)]` models hide soft-deleted rows from every queryset by default (a `"soft_delete"` global scope).
- ORM: `.with_trashed()` lifts the soft-delete scope; lookups from a held row still see deleted rows.
- ORM: `get_or_create`, `first_or_create`, `update_or_create` and their `_tx` forms return `ExecError::SoftDeleted` for soft-deleted matches.
- ORM: `find_or_insert` also returns `ExecError::SoftDeleted`, runs through `get_or_create`, and its errors name `find_or_insert`.
- ORM: the Postgres `SqlExecutor` impls are only `&PgPool`, `&mut PgConnection` and `&mut PgListener`; `&PgPool` names its tenant's schemas.
- ORM: engine v1 internals, per-ledger migrate functions, internal `Dialect` methods and `rustango::sql` derive plumbing are `#[doc(hidden)]`.
- Errors: `PoolError::Connect` carries the `ConnectDiagnosis`, and the permission API passes `ExecError` through.
- Errors: duplicate `SqlError` variants are merged and the dead one is removed.
- API: more public structs, and every struct variant of error and migration-event enums, are `#[non_exhaustive]`.
- API: tenancy context and agent types, `PendingEntry`, `ProvisionPayload`, `QueryError` variants and `ConflictClause::DoUpdate` are `#[non_exhaustive]`.
- API: M2M managers' fields are private.
- Auth: `auth::passkey::verify` is `#[doc(hidden)]`, `TenantPoolInvalidator` and `TenantProvisioner` are sealed, and `OrgGeneration` is crate-private.
- Auth: `auth::permissions::assign_role_tx` and `remove_role_tx` return `TenancyError` instead of `ExecError`.
- Auth: `SsoProvider` is `#[non_exhaustive]`; build it with `SsoProvider::new(slug, kind, client_id, client_secret)`.
- Auth: `SsoSharedOverride` is `#[non_exhaustive]`; build it with `SsoSharedOverride::new(shared_slug)`.
- Auth: `AuthUser` is removed, and `AuthBackend` returns `AuthenticatedUser`.
- Auth: `Principal` and `AuthenticatedUser` have private fields, accessors and builders such as `Principal::user(id).superuser(true).tenant(t)`.
- Auth: a principal's tenant is a `TenantSlug`, and `PrincipalKind::Agent` carries the `AgentId`.
- Auth: `UserId` lives in `rustango::core`, re-exported from `auth`, so `sessions` works without `tenancy`.
- Auth: JWT issue methods, `JwtClaims::user_id_in`, `Principal::may_access`, `McpAgent` and `issue_agent_token` use typed ids.
- Auth: `JwtClaims.typ` is a `TokenType`.
- Auth: `SessionStore::{login, sessions_of, revoke, revoke_all}` take `impl Into<SessionOwner>`; `Session::user()` returns one.
- Auth: `auth::decorators` gates admit users proved by an auth layer (Basic, Bearer, custom) and by the session cookie.
- Auth: a session user reaches a decorated handler as its `Principal`.
- Auth: decorator gates answer 403 to agent tokens and other-tenant or tenantless credentials; admin sessions and impersonation cookies never pass.
- Auth: ViewSet superuser-only fields and ownerless media uploads need a superuser of the routed tenant.
- Auth: `AdminSession.user_id` and `TenantSessionPayload::user_id()` are `None` during impersonation; `uid` and `imp` are private.
- Auth: `tenancy::create_api_key` takes a typed `UserId` instead of an `i64`.
- Auth: `JwtBackend::new` and `JwtLifecycle::new` take a `SessionSecret`.
- Auth: `member_auth::mint_cookie` returns `Err(UnsavedRow)` instead of panicking, and a short JWT key is `JwtError::WeakKey`.
- Auth: passkey `verify_registration` / `verify_authentication` take a user-verification policy, `Required` by default.
- Auth: passkey options ask for `required` verification; touch-only keys need `UserVerification::Preferred`.
- Auth: `TotpSecret` bytes are private, and `TryFrom<Vec<u8>>` enforces `MIN_SECRET_BYTES`.
- Auth: TOTP functions take a `TotpConfig`, which `otpauth_url` writes into the URL.
- Auth: `api_keys::generate_key` returns `NewApiKey { token, prefix, hash }` with a redacted `Debug`.
- Auth: redirecting decorators take a `LoginRequiredConfig` or a login URL, and `tenancy::password` is crate-private.
- Auth: `User` and `AdminUser` always have the `email` column and are `#[non_exhaustive]`, whatever `sso` or `admin-sso` set.
- Auth: `create-user --email` works without `sso`.
- API: `ApiVersion::as_str()` is `None` when the request sent no version.
- Admin: building panics when `fieldsets` omit a required NOT NULL column with no default on an addable table.
- Tenants: `tenancy` pulls in a new `regex` dependency.
- Tenants: schema aliases take the tenant from the connection; `TenantPools` tags each pool, and `&mut TenantConn` names its tenant.
- Tenants: schema aliases refuse unmatched tenants, hand-opened tenant pools, and aliased tables on bare connections outside any tenant scope.
- Tenants: the operator console is built with `OperatorConsole::new(pools, secret)`; the registry comes from the pools.
- Tenants: `OperatorConsole` options are `.read_only()`, `.provisioner(p)`, `.impersonation(..)` and `.brand_storage(s)`.
- Tenants: `TenantPools` accessors are `registry()`, `scoped_pool(org)`, `acquire(org)` and `ddl_pool(org)`.
- Tenants: `scoped_pool(org)` returns `sql::Pool`, and all accessors, `acquire` included, refuse a tenant in maintenance.
- Tenants: `TenantPools::url_template` is new, and an org whose `backend_kind` differs from the pools gets `BackendMismatch`.
- Tenants: `tenancy::migrate_tenants(&pools, dir, MigrateOptions)` migrates registry and tenants on either engine and returns `TenantMigrationReport`.
- Tenants: `TenantMigrationReport` now has `registry`.
- Tenants: engine v1 runners are `#[doc(hidden)]`, and the old Postgres `migrate_tenants` is now `migrate_tenants_pg`.
- Tenants: `TenantPools::with_registry` accepts any backend, and `&mut TenantConn` runs `_on` calls on MySQL and SQLite.
- Tenants: the tenant lookup is a trait impl, so a build without it does not compile.
- Testing: `testkit::matrix::Backend::admin_url` panics when `RUSTANGO_REQUIRE_LIVE` names its backend and the URL is unset.

### Added

- Auth: `require_any_perm(&[..])` and `require_all_perm(&[..])` route layers.
- Auth: `PermRule::any` / `PermRule::all` for `permission_required` and `permission_required_or_403`.
- Auth: `CallerPerms` extractor gives a handler the caller's codenames, read once per request.
- Auth: EdDSA (Ed25519) keys in `jwt-asym` and `OKP` keys in `Jwks`.
- Auth: `jwt-asym` adds RS256 / ES256 with `PublicKey` / `PrivateKey` (PEM), `encode_with_key` and `decode_with_key`.
- Auth: `jwt-jwks` adds `Jwks`, a cached JWKS URL verifier shared with SSO id_tokens.
- Auth: each JWT verifier accepts only its own algorithms, so `alg: none` and public-key HS256 are refused.
- Auth: HS256 stays the default, and `cargo rustango new --features` offers `jwt-asym` and `jwt-jwks`.
- Auth: `auth::jwt::Validation` with `decode_with` / `decode_at_with` checks `iss`, `aud` and leeway, opt-in.
- Auth: mismatches are `JwtError::InvalidIssuer` / `InvalidAudience`.
- Auth: `CacheJtiStore` keeps spent JWT ids in a shared cache, global or per tenant through `CacheJtiStore::in_scope`.
- Auth: `CacheJtiStore` refuses a process-local cache with `UnfitJtiCache`.
- Auth: `DbJtiStore::with_spent_cache(capacity)` keeps spent ids in memory; a `jti_store` bench measures the check.
- Auth: `JwtLifecycle::issue_pair_for_tenant` / `issue_access_for_tenant` bind tokens to a tenant's slug and org id.
- Auth: `JwtLifecycle::issue_pair_for_user` / `issue_pair_for_tenant_user` issue pairs that survive an earlier logout-all.
- Auth: `auth::ApiKeyId`, from `require_auth` and `HmacAuthLayer`, is in request extensions for audit and limits.
- Auth: `auth::session_store::SessionOwner` names a `UserId` or an app key such as `"op:1"`.
- Auth: `core::AgentId`, `JwtClaims::agent_id_in`, `jwt_lifecycle::TokenType` and `ClaimsError`.
- Auth: `SessionSecret::try_from(bytes)` refuses keys under 32 bytes; `auth::passwords::generate(length)` makes a random password.
- Auth: `auth::User::new(username, password_hash)` and `admin::AdminUser::new(username, password_hash)`.
- Auth: all built-in password logins verify through one `PasswordHasherChain`; older hashes are rehashed to argon2id.
- Auth: install a chain with `Cli::password_hashers(chain)` or `auth::password_hashers::configure_password_hashers`; default is argon2id alone.
- Auth: `auth::passwords::verify_login` runs the hasher chain for an app's own login.
- Rate limits: key by `KeyBy::User`, `ApiKey`, `UserRoute` or `KeyBy::custom`, falling back to client IP.
- Rate limits: an `on_limited` hook shapes the 429 body on both limiters.
- ORM: typed ordering `Post::views.desc()` / `.asc()` with `.nulls_first()` / `.nulls_last()` in `order_by` / `reorder`.
- ORM: typed ordering works in `aggregate().order_by` and window `order_by` (no NULL placement in windows).
- ORM: typed expressions `Post::views.f()` (a `ModelExpr<Post>`) in `set_expr`, `eq_expr`, other `*_expr` and `order_by_expr`.
- ORM: arithmetic or comparison with another model's column does not compile.
- ORM: `select_related(Post::author)` and `fetch_with_prefetch(qs, Post::author, ..)` take only a `ForeignKey` column.
- ORM: `sum`, `count`, `avg`, `min`, `max`, window functions, `partition_by`, `group_by` and `sum::<U>(col, ..)` take typed columns.
- ORM: the string forms of these calls stay.
- ORM: `raw_execute_on` / `raw_query_on` run raw SQL on a `PoolConn`, `PoolTx` or `Pool`.
- ORM: `sql::compile_with_names` and `with_schema_names` run a compile or task with a tenant's `SchemaNames`.
- ORM: `CurrentTask` is the task's `SchemaSource`, and `SchemaSource::own_name` gives a tenant's own database name.
- ORM: `sql::tenant_schema_strict` / `tenant_databases` (and `_on`) accept only alias keys or the tenant's own databases.
- ORM: other names are `SchemaAliasError::NotOwn`, and `SchemaSource::own_name()` names the source's tenant.
- ORM: constructors `Join::inner` / `left` / `new`, `WindowFrame::rows` / `range` / `new`, `PageInfo::new`, and query IR `new`.
- API: constructors `Operator::new`, `OrgHost::new`, `TenantDatabase::new`, `UsedJti::new`, `SharedSsoProvider::new` and `SchemaSnapshot::new`.
- API: constructors `IndexSnapshot::new`, `NormalizedUser::new`, `TokenResponse::new`, and OpenAPI `Info`, `Server`, `Tag`, `License`, `MediaType`, `Header`.
- API: constructors for `TenantContext`, `WebhookState`, `PendingEntry`, `ConflictClause::do_update` and the agent models.
- Errors: `MigrateError::V2 { code, .. }` with public `migrate::v2::Code`, and `MigrateError::Stopped`.
- Errors: `JtiStore` methods return `Result` with `JtiStoreError`, so a store outage refuses tokens.
- Errors: `TenancyError::{SchemaModeUnsupported, MissingDatabaseUrl, BackendMismatch, BadOrgRow}` and `SqlError::FeatureNotSupportedInDialect`.
- Errors: `core::tenant::StoredValueCheck`, returned by `Org::check_stored_values`, can be named.
- ViewSet: `OwnedBy::subject(kind, column)` scopes rows to the request's `ActingSubject` on every action, including create.
- ViewSet: only a `SubjectResolver` mounted with `RouterAuthExt::resolve_subject` sets the subject; none fails closed.
- ViewSet: `ViewSet::select_related`, `prefetch_related` and `prefetch_related_filtered` fill serializer `nested`, `slug`, `many` in fixed query counts.
- ViewSet: related rows stay inside their model's soft-delete and queryset scopes.
- ViewSet: `ViewSetPerms::with_list_any(…)` through `with_destroy_any(…)` require one of several codenames, on top of all-of lists.
- ViewSet: `ViewSet::without(WriteAction)` drops create, update or destroy from router and OpenAPI; the verb answers 405.
- Serializers: `SerializerContext` and `from_model_in` / `to_value_in` render for the caller.
- Serializers: `#[serializer(requires_perm = "…")]` hides a field without the codename; a ViewSet write sending it is 403.
- Serializers: `#[serializer(method = "…", context)]`; ViewSets render an unloaded `nested(strict)` field as `null`.
- API: `VersionStrategy::or_default(version)` sets the version when none is sent; a `Query` version is percent-decoded.
- API: `openapi_router` (`/openapi.json`, `/docs`, `/redoc`) needs only the `openapi` feature, without `admin`.
- API: `Cli::request_id` / `server::Builder::request_id` set the framework `RequestIdLayer`, such as `always_generate()`.
- API: an inner `always_generate` layer also replaces an id from a trusted proxy's header.
- Server: a failed bind names the address and how to change it (`--bind`, `RUSTANGO_BIND`, `[server] bind`, `serve(addr)`).
- Cache: `RedisCache::get_many` uses one `MGET`.
- Cache: `cache::configure_shared(cache)` installs a shared cache; `Cli` connects `[cache] backend = "redis"` at `runserver`.
- Cache: account lockout, login limits, `RateLimitLayer` and the HMAC nonce store use the shared cache by default.
- Cache: `cache::OnStoreError::{Allow, Deny}` with `.on_store_error(..)` on `RateLimitLayer`, `CacheRateLimitLayer` and `LoginThrottle`.
- Cache: `HmacAuthLayer` and `IdempotencyLayer` take it too; `Deny` answers 429 (limiters) or 503, `Allow` is default.
- Cache: boot warns once per security store that counts per process or stores nothing; `cache::warn_weak_stores()` does too.
- Storage: Azure Entra ID via `AzureConfig::entra(account, AzureIdentity::managed_identity(), container)`, no account key.
- Storage: `workload_identity_from_env()` and `ClientSecret {..}` identities work too; account-key setups are unchanged.
- Storage: Entra ID uses bearer tokens and user delegation SAS for `presigned_get_url` / `presigned_put_url`, cached, retried on 401.
- Operator console: the sign-in page says site users sign in at `your-site.<apex>`.
- Migrations: `[migrate] boot = "migrate" | "wait" | "off"` and `Cli::migrate_on_boot(MigrateOnBoot::Wait)`.
- Migrations: in wait mode a v2 server never migrates and keeps `/ready` at 503 until migrated.
- Migrations: `[migrate] engine = "v1" | "v2"`; boot refuses a missing migrations dir or the other engine's files.
- Migrations: `MigrateExit` and `manage::exit_code`: 0 done, 65 refused, 69 lock lost or timed out, 75 resumable, 1 otherwise.
- Migrations: new `MigrateError` variants `LockLost`, `HungLockHolder`, `MigrationsDirMissing` and `TenantsFailed`.
- Migrations: `[migrate] table_lock_timeout_secs` and `--table-lock-timeout <secs>` (default 5 s) bound table and row lock waits.
- Migrations: `with_table_lock_timeout` and `TableLockTimeout::install` set it in code; expiry is `MigrateError::TableLocked`.
- Migrations: `migrate::Builder::fake_initial(bool)` and `Builder::migrate_with_progress`.
- Migrations: engine v1 adds `migrate --fake <name> [--system]` on a single database.
- Migrations: engine v1 adds `--accept-data-loss` on `downgrade` and `migrate <target>`, plus `Builder::accept_data_loss` / `Builder::downgrade_plan`.
- Migrations: `#[rustango(schema = "…")]` puts a model on a table in another database (MySQL) or schema (Postgres).
- Tenants: `[tenancy.schema_aliases]` resolves a logical schema name per tenant (`pattern`, `no_tenant`, `map`).
- Tenants: a `map` entry with no capture is a shared name, for unmanaged models only.
- Tenants: alias rules match whole names, templates use every capture, one rule per process, one schema per table name.
- Tenants: changing the alias rule for existing tenants is not supported.
- Tenants: `sql::tenant_schema` / `tenant_schema_on` give physical names, refusals are `SchemaAliasError`, and `migrate::downgrade_plan` prints rollbacks.
- Tenants: registry table `rustango_tenant_siblings` records one owner per sibling database or schema; sibling names are lowercase.
- Tenants: tenant runs claim, create and grant siblings (shared read-only), and refuse names that differ from the claimed ones.
- Tenants: `TenancyError::SiblingRights` refuses a login that cannot migrate a sibling, including under MySQL `partial_revokes`.
- Tenants: `create-tenant` refuses an own or sibling name that is shared, the registry's, or claimed by another tenant.
- Tenants: in schema mode `create-tenant` also refuses another tenant's schema name.
- Tenants: a MySQL tenant on a saved server gets new siblings at create; an existing sibling is refused.
- Tenants: `purge-tenant` drops only the tenant's claimed siblings, never shared ones, and removes its claims.
- Migrations: engine v2 adds `schema` on `create_table` and a `move_table` op; `--plan` prints `-- places: <logical> = <physical>`.
- Migrations: placed files stamp the lowest `format` / op `v`; resume probes written locations, and `dbmigrate adopt` keeps `schema`.
- Migrations: `MV2-E035` refuses placed files on SQLite or in `every_database`; `MV2-E036` refuses models the rule cannot serve.
- Migrations: `MV2-E037` refuses `create_table` or `move_table` onto taken names, including MySQL moves of tables with triggers.
- Migrations: engine v1 runs placed tables, and `makemigrations` refuses a changed `schema` with `MigrateError::MovedTable`.
- Migrations: a placed table with no per-tenant names (no rule, or `no_tenant = "logical"`) is refused before DDL.
- Docs: `docs/deploying-kubernetes.md` covers migration jobs, probes, rollouts and PgBouncer.
- Docs: `docs/roadmap.md` shows the road to 1.0 and feature status.
- Docs: `docs/stability.md` sets the 1.0 semver, deprecation-major and MSRV promise.
- Docs: `docs/orm.md` documents strict and relaxed ORM, `set_typed`, `Column::set` and `Column::set_expr`.
- Testing: `migrate_v2_k8s_tri` kills real migrate processes on three backends; test-only `_failpoints` adds its pause point.

### Changed

- CLI: `cargo rustango new` and the generated README link Rustango and Rustango CMS and ask for stars.
- Jobs: `PgJobQueue` reclaims its `queue_name` rows locked over 5 minutes by default; `.no_reclaim()` turns it off.
- Auth: a request reads the caller's codenames once for all checks, including `require_perm`, `has_perm`, `has_any_perm`, `has_all_perms` and `user_permissions`.
- Auth: codenames compare exactly on every backend, MySQL included.
- Errors: the `RuleChanged` schema-alias refusal points at the "Changing the rule" docs.
- Docs: `ExecError::is_not_found()` is the stable "no row" check.

### Removed

- ORM: model-level `where_*`, `query()` (use `objects()`) and `sum` / `avg` / `min` / `max` (use `QuerySet`) are removed.
- API: root aliases such as `rustango::cors` and `rustango::jwt` are removed; see UPGRADING.md.
- API: `tenancy::{Org, TenantSlug, User, Principal, ...}` and `tenancy::{permissions, principal, request_tenant}` old paths are removed.
- API: `admin::object_permissions`, `migrate::manage`, `auth::oauth2::ClientConfig` and `TenantPool::pool()` are removed; see UPGRADING.md.
- Tenants: `DatabasePools`, `DatabaseTenant`, `DatabaseTenantContext`, `DatabaseTenantRejection`, `DatabasePool` and `DatabaseConn` are removed.
- Tenants: use `TenantPools` with `url_template` and `TenantContext` instead.
- Tenants: the six `operator_console::router*` constructors are removed.
- Tenants: `TenantPools::{scoped_pool, pool_for_org}` no longer return `PgPool` / `TenantPool`.
- Tenants: `database_pool_for_org`, `database_acquire`, `registry_inner` and `scoped_pool_dyn` are removed.
- Tenants: `TenantPool`, `NoSchemaPool` and `TenantDb::SchemaPool` are removed.
- Tenants: `DefaultTenantDb` and default `DB` on `Tenant`, `TenantContext`, `TenantPools`, `TenantConn` are removed.
- Tenants: `TenantAdminBuilder` and `Builder` also lose the default `DB`; name the backend or take `TenantScope`.

### Fixed

- Admin: change-password and TOTP pages refuse an impersonating operator, and `SessionUser` ignores impersonation cookies.
- Auth: `JwtLifecycle::refresh` and `refresh_with` keep the login's `iat`, so logout-all and password changes end refreshed chains.
- Auth: `JwtLifecycle` tokens carry `iat`, so `JwtBackend` ends them on logout-all and password change.
- Auth: a token with no `iat` is refused everywhere.
- Auth: `JwtLifecycle::refresh_with` keeps the tenant binding and session claims.
- Auth: `POST /api/auth/refresh` answers 503 with `Retry-After` when the JTI store write fails.
- Auth: `RESERVED_CLAIM_NAMES` covers `iat`, `tenant`, `org_id`, `kind`, `pwf`, `sat` and `fam`, refused at issue.
- ORM: `QuerySet` `IN` / `NOT IN` lists drop duplicates and return `ExecError::InListUnsplittable` past the bind cap.
- ORM: `in_bulk_on` drops duplicates before checking the bind cap, as `in_bulk` does.
- ORM: `#[derive(Model)]` follows rustango's features for Postgres, so apps need no `postgres` feature of their own.
- ORM: `tenant_schema_on` on a bare Postgres database-mode connection names the tenant by `current_database()`.
- ViewSet: `#[derive(ViewSet)]` with `permissions(...)` compiles in the app's crate.
- Testing: `tri_dialect_test!` gates backends on rustango's features, not the calling crate's.
- Tenants: `runserver` picks the registry backend from the URL scheme.
- Tenants: shared names in `[tenancy.schema_aliases]` must be lowercase sibling names, never reserved (`public`, `sys`, `pg_*`).
- Tenants: a rendered sibling name that is reserved is refused.
- Tenants: boot, manage verbs and `migrate_tenants` refuse a registry whose name the alias pattern matches.
- Tenants: the schema-alias names cache drops one entry at its cap.
- Tenants: `#[rustango(schema = "…")]` over 63 bytes is a compile error.
- Tenants: `TenantMigrationOutcome::databases` lists only the tenant's own database and per-tenant siblings.
- Tenants: schema mode refuses a tenant migration's `create_extension` unless the extension is already in `extensions`.
- API: one `X-Request-Id` per request, even with a second `RequestIdLayer`.
- API: `Egress::check` times out its own DNS lookup with `TargetError::Dns("lookup timed out")`.
- Scheduler: `scheduler::Handle::shutdown` waits up to `Scheduler::shutdown_grace` (10s) for aborted jobs and `once_per_period` lock release.
- Jobs: dead jobs move to `rustango_jobs_failed` before the dead-letter callback; `PgJobQueue::purge_failed_jobs` deletes old rows.
- Jobs: a queue without its tables fails with `JobError::TableMissing`; a failed queue read is `JobError::Store`.
- Jobs: first dispatch inside `atomic` reads columns on the block's connection; a failed read is an error.
- Migrations: `migrate_embedded_v2` runs the system chain first, takes one `embed_migrations!` folder per app, returns `EmbeddedReport`.
- Migrations: wait mode also waits for every database a `database` file targets.
- Migrations: a failed data step exits 1 as `MigrateError::DataStep` with ledger error class `step`.
- Migrations: engine v1 no longer reruns a partly applied `"atomic": false` migration from its first operation.
- Migrations: engine v1 rollback needs `--accept-data-loss` to re-create a dropped table or column empty.
- Migrations: engine v1 does not record squash or fake-initial over tables whose columns differ from the snapshot.
- Migrations: v2 boot refuses a missing migrations dir instead of falling back to v1.
- Migrations: `Builder::migrate` creates no directory, so read-only images boot.
- Migrations: a new plan takes over a killed fleet run once its heartbeat is older than `[migrate] boot_stale_after_secs`.
- Migrations: `dbmigrate down` stops on SIGTERM after the current unit, records `stopped`, and refreshes its heartbeat.
- Migrations: `apply --max-duration` with work left exits 75.
- Migrations: engine v2 schema units set no `statement_timeout` or `max_execution_time`.
- Migrations: PostgreSQL long transactional units keep a current heartbeat, and `F::Now` is `statement_timestamp()`.
- Migrations: the lock's session check gives up after 10 s as a lost lock.
- Migrations: PostgreSQL checks `pg_locks` for its own backend and drops silent lock sessions after about a minute.
- Migrations: an in-flight lock check finishes when the run ends, avoiding false "lock lost".
- Migrations: MySQL lock sessions idle out after 60 s.
- Migrations: the lock refuses transaction-mode poolers with `MigrateError::TransactionPooler`.
- Migrations: on PostgreSQL a resumed run ends a DDL session only while it still runs the unit's statement.
- Migrations: `[migrate] database_url` (`RUSTANGO__MIGRATE__DATABASE_URL`) gives migrations their own connection, past a transaction-mode pooler.
- Migrations: under tenancy that URL covers the registry and schema-mode tenants.
- Migrations: every unit of both engines uses the lock timeout, PostgreSQL transactional DDL and engine v1 included.
- Migrations: `makemigrations`, `dbmigrate make` and `check` refuse conflicting index or constraint names with `MigrateError::NameClash`.
- Migrations: v2 `squash` keeps `create_extension` and stateless `raw_sql` ops in the checkpoint.
- Migrations: squash refuses a range that renames, drops or adds an expression after such SQL.
- Migrations: tenancy setup sees checkpoint extensions, and `check --drift` reports missing or misplaced ones on Postgres.
- Migrations: v2 `make` writes an `every_database` `create_extension citext` file when a case-insensitive column needs it.
- Migrations: `dbmigrate apply <app>:<id>` on a `database` alias runs only that file and its ancestors.
- Migrations: an applied target on an alias asks for `--allow-rollback`, as with `--database`.
- Migrations: `dbmigrate apply <id> --database <alias>` refuses another database's file.
- Migrations: `dbmigrate apply <id>` resumes a failed or stopped file and refuses ledger states from newer releases.
- Migrations: `dbmigrate apply` runs databases in `depends_on` order and refuses dependency cycles at load.
- Migrations: `dbmigrate apply --database <alias>` refuses files whose `depends_on` is pending on another database.
- Migrations: `dbmigrate down --to` without a ledger refuses without creating ledger tables.
- Migrations: `dbmigrate sql <id>` refuses an id two apps share.
- Migrations: `dbmigrate squash --prune --app <app>` reads the ledger of the app's own database.
- Migrations: fresh installs skip `on_fresh: "skip"` steps on every path and record them as no-ops.
- Migrations: `adopt_column` creates missing indexes over a hand-added column.
- Migrations: SQLite `apply --plan` and online `check` handle batched moves over tables still pending.
- Migrations: `check --deploy` collation advice and MySQL docs say the database default decides `=` and `unique`.
- Migrations: the `admin_demo` system chain matches the models, and CI fails when migrate writes into demo trees.
- Migrations: the `migration_v2_lab` example reads `config/` and uses migrate exit codes.
- Testing: `tenancy_manage_mysql_live` uses its own databases.
- Database: a SQLite file-open timeout is diagnosed as a busy or locked file, naming `database.pool_acquire_timeout_secs`.
- Email: mail doubles and address checks accept IP literals and refuse domains over 254 bytes, also without `email-smtp`.
- Build: `auth_demo` builds warning-free on generic-array 0.14.9.

### Security

- Auth: non-superusers grant, revoke and assign only codenames they hold, and never change their own roles or grants.
- Auth: admin, grant helpers and `assign_role_tx` enforce this with `TenancyError::GrantRefused`.
- Admin: non-superusers cannot edit grant rows through inlines; deleting or renaming a role counts as revoking its codenames.
- Auth: roles have a `managed` flag; `get_or_create_role` and SSO role maps refuse unmanaged roles.
- Auth: only superusers create, rename, delete or change managed roles in the admin.
- Auth: `manage adopt-role` and `permissions::adopt_role` mark a role managed; system step `rustango_tenancy_role_managed` adds the column.
- Auth: every role and permission change writes an audit row, in its transaction, naming the grantor.
- Admin: the tenant admin requires `auth.access_admin` for non-superusers, else 403.
- Admin: opt out with `TenantAdminBuilder::require_access_admin(false)`, `server::Builder::admin_require_access_admin(false)` or `[admin] require_access_admin = false`.
- Admin: `TenantAdminBuilder::build()` compiles only after `with_session(secret)` or `without_auth("reason")`.
- MCP: `mcp::router(pool)` and `mcp::tenant_router()` return `UnauthedMcpRouter`, which needs an auth choice to mount.
- MCP: choose `.with_auth(McpAuth::signed_in())`, `.with_custom_auth(layer, "what it checks")` or `.allow_unauthenticated("reason")`.
- MCP: skill and permission codenames match exactly on every backend.
- Jobs: the database queue uses only job tables in its own schema, else `JobError::TableMissing`.
- Jobs: `reclaim_stuck_jobs` and `purge_failed_jobs` check the schema too and return `JobError`.
- Rate limits: per-user, per-key, per-header and custom buckets count per tenant on both limiters.
- Auth: `require_bearer` sets the request's `TenantSlug` and answers 403 when an outer layer bound another tenant.
- Auth: `record_failure_for`, `is_locked_for` and `clear_for` take `UserAccount` (`Tenant(tenant, id)` or `Global(id)`).
- Auth: `account_lockout` `_by_id` functions are removed; use the `_for` functions.
- Auth: login limits check the per-IP limit before reserving the account.
- Tenants: schema aliases refuse sibling names that match the pattern, adjacent template captures, and names another tenant's rule renders.
- Tenants: Postgres schema logins are granted only sibling schemas claimed for that tenant.
- Tenants: the ORM refuses writes to shared-name models with `SchemaAliasError::SharedReadOnly`.
- Tenants: engine v1 refuses a managed model on a shared name, or an FK into one.
- Tenants: a MySQL claimed name has one owner however the host is spelled, and collision errors hide the other tenant.
- Tenants: in prod, `server::Builder` and `Cli` need `allow_only(..)` or `allow_any_tenant("reason")` on `HeaderResolver`.
- Tenants: an open `HeaderResolver` fails boot with `TenancyError::OpenHeaderResolver`.
- Tenants: `ChainResolver::push` and `TenantAdminBuilder::build` panic in prod on an open `HeaderResolver`, via `OrgResolver::check_boot`.
- ViewSet: write bodies must be JSON; any other or missing `Content-Type` is 415; `accept_forms()` (`#[viewset(accept_forms)]`) allows urlencoded.
- ViewSet: a principal bound to no tenant gets 403 on tenant ViewSets.
- ViewSet: `resolve_subject` runs, and the subject is read, only for principals of the routed tenant.
- ViewSet: `rustango_permissions`, `rustango_roles`, `rustango_role_permissions`, `rustango_user_roles` and `rustango_user_permissions` are `admin_only`.
- ViewSet: `rustango_agent_skills`, `_skill_tools`, `_skill_permissions` and `_skill_resources` are `admin_only`.
- ViewSet: ViewSets and template views refuse to mount on `admin_only` tables.
- Media: `MediaPerms` reads grants from the routed tenant's database.
- HTTP: `HttpClient` follows no redirects unless `.redirects(n)`; off-origin hops drop caller headers.
- HTTP: https-to-http and cross-origin 307/308 with a body are not followed.
- HTTP: `.egress(Egress::public()?)` checks every URL, redirects included (`HttpError::Target`).
- HTTP: `Egress::tenant_allowed()` (`http-client`) allows public addresses plus `RUSTANGO_TENANT_OUTBOUND_ALLOW` for tenant URLs.
- HTTP: `public_or_allowed()` is for operator-set URLs only.
- Auth: `Jwks::decode` refuses a `Validation` with no audience (`JwtError::AudienceRequired`).
- Auth: JWKS key sets are cached per URL, egress policy and client hook.
- Dependencies: serde_json 1.0.157+ is required because of published advisories.
- Dependencies: lettre 0.11.26+ is required because of published advisories.

## [0.90.0] — 2026-12-05

### Breaking changes

What to change in your app is in [UPGRADING.md](UPGRADING.md).

- Database: sqlx is 0.9.1; bundled SQLite is 3.54 from `libsqlite3-sys` 0.39+ (RUSTSEC-2026-0459 fixed).
- MySQL: `caching_sha2_password` logins need TLS, since sqlx's RSA login is not built in.
- MySQL: a refused login is diagnosed as a TLS fault.
- MySQL: `add-db-server`, `test-db-server` and the console warn on servers saved with TLS `disable`.
- MySQL: pools set collation `utf8mb4_unicode_ci`; a URL's `collation=` wins, and non-utf8mb4 `charset=` keeps its default.
- PostgreSQL: a URL's `hostaddr` counts before `host` when matching pools, tenant databases and servers.
- PostgreSQL: schema-scoped pools refuse a schema name holding a tab or line break.
- ORM: `ensure_table*`, `orm::audit` pool functions and `PgJobQueue::reclaim_stuck_jobs*` return `ExecError`, not `sqlx::Error`.
- ORM: `run_ddl_idempotent`, `user_roles_qs_pool` and `PoolTx::commit` / `rollback` also return `ExecError`.
- ORM: refusals keep their variant instead of becoming `Protocol` text.
- API: user-built config, options and settings structs are `#[non_exhaustive]`; use `Default`/`new` and `with_*` setters.
- Templates: Tera is 2.4 (was 1.20), re-exported as `rustango::templates::tera`; see UPGRADING.md for syntax changes.
- Templates: `json_encode` escapes `<`, `>`, `&`, U+2028 and U+2029 as `\uXXXX`.
- Build: `default` features are `postgres`, `manage`, `admin`, `config`, `serializer`, `runserver`, `template_views`, `email`.
- Build: `batteries` keeps the old full feature set.
- Build: minimum Rust is 1.94 (was 1.88); it rises only in minor releases, at most N-2 stable.
- HTTP: reqwest is 0.13 with rustls on ring and webpki roots; `aws-lc-sys` and `aws-lc-rs` are banned.
- HTTP: reqwest hooks are in semver-exempt `rustango::http::reqwest` (also `http_client::reqwest`).
- HTTP: those hooks are `client_builder()`, `client()`, `ClientConfig`, `FromReqwest`, `WithHttp` and `WithClientConfig`.
- HTTP: no public error converts from `reqwest::Error`.
- HTTP: `Egress::public()` and `public_or_allowed()` return `TargetError` (new `Client` variant).
- HTTP: `CheckedTarget::url()` returns `&str`.
- API: `jobs::Job`, `jobs::JobQueue` and `oauth2::ProviderLoader` use native async (`-> impl Future + Send`).
- API: traits used as `dyn` keep `#[async_trait]`; `jobs` and `oauth2` no longer pull `async-trait`.
- Tenants: code is generic over sealed `TenantDb` instead of `sqlx::Database` plus `sql::Pool: From<sqlx::Pool<DB>>`.
- Tenants: `database_pool_for_org` returns the pool itself; MySQL and SQLite `TenantPool` cannot hold a schema-mode value.

### Added

- ORM: `ExecError::is_not_found()` and `ExecError::db_code()` (SQLSTATE, or SQLite result code).
- Testing: `testkit::sql::{query, query_as, query_scalar, raw_sql}` run raw sqlx on runtime SQL.
- CLI: `manage check --templates [--dir <path>]...` reports template syntax errors and unknown names, without a database.
- Templates: `templates::extensions::load_glob` loads into your own Tera; `EmailRenderer::from_tera` builds a renderer from it.
- Templates: `default_filters::FILTERS` lists the built-in filters.
- Docs: RELEASING.md states the stored-format policy, tested against files from 0.69.0, 0.71.0 and 0.80.0.

### Changed

- Templates: `html_tera()` registers all rustango filters, functions and `register_template_filter!` extensions.
- Templates: user filters keep their signature through a JSON adapter.
- ORM: `core`, `sql`, `query`, `migrate` and `orm` no longer depend on `tenancy`, `api::openapi`, `i18n` or `email`.
- ORM: `m2m_changed`, admin writes and tenant resolution use registered hooks; public paths are unchanged.
- Jobs: queued email jobs and webhook deliveries decode with optional fields left out.

### Fixed

- Admin: a signed-out visit to a nested admin root returns to the prefix after login.
- Admin: a failed create names the missing required column.
- Admin: boot warns about forms that omit a required column with no default.
- Migrations: v2 boot and status tolerate ledger plans from newer releases; only resume or rollback is refused.
- Migrations: v2 boot warns and skips unknown ledger states, unless its files would run past them.
- Migrations: status marks unknown states `[?]`, and rollback or prune over them is refused.
- Migrations: `make_data_migration`, `make_data_migration_in_scope` and `append_data_op` no longer need `postgres`.
- Migrations: the examples' system migration chains match the framework models.
- PostgreSQL: errors no longer end in ` at line N`.
- Tenants: `cookbook_blog` passes its settings to `Cli`, so `create-tenant` uses `[tenancy] apex_domain`.
- Tenants: SQLite or MySQL `runserver` names the missing Cargo feature instead of timing out.
- CLI: `dbmigrate --help` lists `apply --resume-forward`.
- Operator console: the new-tenant form capitalises `Database` and `Skip`.

### Deprecated

- `oauth2::ClientConfig`: use `rustango::http::reqwest::ClientConfig`.

### Removed

- API: `Cli::api` no longer injects `Extension<sqlx::PgPool>`; take `Extension<rustango::sql::Pool>`.
- Build: the `rustango-orm-macros` crate is yanked; use `rustango`'s `Model`, `Form` and `embed_migrations!`.

Older versions, up to 0.80.0, are in [history/CHANGELOG.md](https://github.com/ujeenet/rustango/blob/main/history/CHANGELOG.md).
