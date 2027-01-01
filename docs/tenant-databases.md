# Tenant databases on a saved server

A database-mode tenant can bring its own database URL, or rustango can make
the database for it. This page is the second path, end to end: save a server,
test it, create tenants on it, manage their logins, purge them.

rustango makes each tenant a database named as the slug (or by
[a rule of yours](#8-database-names-tenancyprovision)) and a login of its
own, granted that database only. It records both in
`rustango_tenant_databases`. The login's password is derived, not stored (see
[5](#5-a-tenants-own-login)). Only a recorded database is ever dropped by
rustango.

How the two storage modes, pools and routing fit together is on
[Multi-tenancy](tenancy.md).

## Table of contents

- [Before you start](#before-you-start)
- [Rights](#rights)
- [1. Set the secret key](#1-set-the-secret-key)
- [2. Save the server](#2-save-the-server)
- [3. Test it](#3-test-it)
- [4. Create a tenant](#4-create-a-tenant)
- [5. A tenant's own login](#5-a-tenants-own-login)
- [6. Purge a tenant](#6-purge-a-tenant)
- [7. Create a tenant from its name](#7-create-a-tenant-from-its-name)
- [8. Database names: `[tenancy.provision]`](#8-database-names-tenancyprovision)
- [9. App setup after a create](#9-app-setup-after-a-create)
- [10. The registry admin](#10-the-registry-admin)
- [The secret key: backup and rotation](#the-secret-key-backup-and-rotation)
- [Backup and restore](#backup-and-restore)
- [PostgreSQL notes](#postgresql-notes)
- [MySQL notes](#mysql-notes)
- [Changing the rule](#changing-the-rule)
- [Names from stored data](#names-from-stored-data)
- [Local development with Docker](#local-development-with-docker)

## Before you start

- The server runs the registry's backend. A Postgres registry makes Postgres
  tenants, and so on.
- **PostgreSQL 15 or later.** Before 15 every login may create tables in the
  `public` schema of every database, the registry's included. `test-db-server`
  refuses older servers.
- The admin login needs these rights:

| Backend | Rights |
|---|---|
| PostgreSQL | `CREATEDB` and `CREATEROLE`, or superuser |
| MySQL / MariaDB | global `CREATE`, `DROP`, `CREATE USER`, and every database privilege `WITH GRANT OPTION` |
| SQLite | a writable directory; tenants are `<dir>/<slug>.db` |

Rights from MySQL roles count when the role is active by default
(`SET DEFAULT ROLE`). See [Rights](#rights) for the full picture.

## Rights

Each way of creating a tenant uses a different login and needs different
rights. **Test connection**, `test-db-server` and the create itself check
the same list, name what is missing and print the statements that fix it.
A create is refused before anything is made.

| Option | Where the data lives | Login used | Tenant's own login | Rights needed |
|---|---|---|---|---|
| Database, new on a saved server | a new database named as the slug | the server's admin login, once | yes | create databases, create logins, grant |
| Database, existing URL | the database in the URL | the login in the URL | the URL's | none: nothing is created; the login must create tables |
| Database on the registry's server | an existing database there | the registry's (`DB_USER`), shared | no, not isolated | none: nothing is created |
| Schema (PostgreSQL only) | a schema in the registry database | the registry's (`DB_USER`), to create it | yes, a role of its own by default (see [tenancy](tenancy.md)) | `CREATE` on the registry database, and `CREATEROLE` |

To give a login the rights, run as an admin. MySQL / MariaDB, as `root`:

```sql
GRANT CREATE, DROP, CREATE USER ON *.* TO 'rustango'@'%';
GRANT ALL PRIVILEGES ON *.* TO 'rustango'@'%' WITH GRANT OPTION;
```

PostgreSQL, as a superuser:

```sql
ALTER ROLE rustango CREATEDB CREATEROLE;
-- schema mode: the registry's login
GRANT CREATE ON DATABASE app TO rustango;
```

The generated docker-compose's MySQL login `rustango` has rights on its own
database only: save the server with `root` as its admin login instead. When
the server will not say what a login may do, the check reports "unknown" and
lets the create try. Or skip all of this: use an existing database URL.

## 1. Set the secret key

Server passwords and new tenant URLs are stored sealed (`enc:v1:`), with a key
derived from `RUSTANGO_SECRET_KEY`. Use 32 or more random bytes:

```bash
export RUSTANGO_SECRET_KEY="$(openssl rand -base64 48)"
```

In PowerShell:

```powershell
$bytes = New-Object byte[] 48
[Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
$env:RUSTANGO_SECRET_KEY = [Convert]::ToBase64String($bytes)
```

Without a key, or with a blank one, a server password is refused and a tenant
URL is stored unsealed with a warning (refused under
`RUSTANGO_REQUIRE_SEALED_SECRETS=1`). The console's database server pages and
its **New tenant** page show a banner while the key is missing or short.

On the dev and test tiers (`RUSTANGO_ENV` unset, `dev` or `test`) an unset key
falls back to one saved in `var/.rustango_secret.key`, in every binary that
seals or opens. The file is looked up from the working directory up to the
Cargo workspace root (the nearest dir with `Cargo.lock`); a new one is created
in that root, or in the working directory outside a Cargo project. Once you set
`RUSTANGO_SECRET_KEY`, open the values the file sealed with:

```bash
export RUSTANGO_SECRET_KEY_PREVIOUS="$(base64 < var/.rustango_secret.key | tr -d "\n")"
```

In PowerShell:

```powershell
$env:RUSTANGO_SECRET_KEY_PREVIOUS = [Convert]::ToBase64String([IO.File]::ReadAllBytes((Resolve-Path "var/.rustango_secret.key")))
```

then re-seal them as in [rotation](#the-secret-key-backup-and-rotation).

## 2. Save the server

Console: **Organizations → Database servers**. CLI:

```bash
cargo run -- add-db-server main --host db.internal --user admin --tls require
```

The password is asked at a hidden prompt and stored sealed. TLS defaults to
`require`. See [manage.md](manage.md) for every flag.

## 3. Test it

```bash
cargo run -- test-db-server main
```

It logs in and reports the server version and, one line each, whether the
admin may create databases, create logins and grant rights. When one is
missing it names it and prints the statements that fix it (see
[Rights](#rights)). On the console's **New tenant**
page, **Test connection** with a slug also runs every check a create runs
before any DDL: slug free, routing free, and no database or login of that
name.

## 4. Create a tenant

Console: **Organizations → New tenant**, database mode, **Create a new
database on a saved server**. CLI:

```bash
cargo run -- create-tenant acme --server main
```

The run creates the database, the login and the grant, signs in as the new
login, registers the tenant, runs its migrations and activates it. A failure
after the database exists drops what the run made. The tenant's URL holds the
new login and holds no password: every pod derives it (see
[5](#5-a-tenants-own-login)).

The tenant's `backend_kind` is the registry's backend, stored as `postgres`,
`mysql` or `sqlite`. Older rows that say `pg`, `postgresql`, `mariadb` or
`sqlite3` still read; `check-tenants` lists them and `repair-tenant` rewrites
them.

To give the tenant its first admin, fill in the admin email on the form
(username optional; it defaults to the email), or on the CLI:

```bash
cargo run -- create-tenant acme --server main --admin-email admin@example.com
```

The run creates a superuser with no usable password, before the tenant goes
live. The admin sets their own password through a link that works once, for
72 hours, on this tenant only. With `Builder::first_admin_mailer` it is mailed
to them; otherwise the console shows it **once** after you submit, and the CLI
prints it. Copy it then. A lost or expired link:
`cargo run -- set-password-link acme admin@example.com`. Details:
[First admin](operator-console.md#first-admin).

## 5. A tenant's own login

A database tenant logs in as a login of its own on PostgreSQL and MySQL /
MariaDB. Its password is never typed or stored. Every pod derives it from
`RUSTANGO_TENANT_ROLE_SECRET` (base64, 32+ bytes: `openssl rand -base64 32`,
the same on every process) and the tenant's `login_generation`. The tenant's
URL holds the login name and no password. A SQLite tenant has no login: its
isolation is its file.

Do you keep the secret in a secret manager and not in the environment? Hand it
over in code: `TenantPools::login_secrets(LoginDeriver::new(current, previous))`.

`ensure-tenant-roles` manages these logins. Pick one action, or none to
create and refresh every own login:

```bash
cargo run -- ensure-tenant-roles --check                    # read-only; non-zero while a tenant is shared
cargo run -- ensure-tenant-roles --adopt --tenant acme      # move acme to its own login
cargo run -- ensure-tenant-roles --rotate-generation --tenant acme
cargo run -- ensure-tenant-roles --rotate                   # after a new secret
cargo run -- ensure-tenant-roles --discard-old              # after unsetting _PREVIOUS
```

- `--check` changes nothing. It prints one line per tenant and exits non-zero
  while a tenant is shared or not isolated.
- A login's rights cover the tenant's database and every database the app's
  setup made with `create_database`.
- `--adopt` moves a tenant made before 0.96, or one on a shared login, to its
  own login without downtime: the new login is made and granted, MySQL views,
  routines, triggers and events are recreated under it, the URL is switched
  (compare-and-set), and after other pods have read it the old login's objects
  and grants are handed over. A login made before 0.96 is dropped; a shared
  one keeps everything it has elsewhere. An `env://` reference or a
  `url_template` URL is refused: change it there. It needs `--tenant`.
- A run that stopped is finished by running `--adopt` again: it first puts
  back any object it dropped, and after the switch it only hands the old login
  over. Without `RUSTANGO_SECRET_KEY` the switched URL is stored without a
  password; pods fill in the derived one.
- `--rotate-generation` gives one tenant a new password. It needs `--tenant`.
  It is refused while `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` is set.
  On MySQL 8.0.14+ the old one stays valid for two poll intervals; on
  PostgreSQL and MariaDB other pods may fail new connections for up to one
  poll interval.
- `--rotate` and `--discard-old` follow a new fleet secret, below.

**Rotate the fleet secret.**

1. Set the new value in `RUSTANGO_TENANT_ROLE_SECRET` and the old one in
   `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS`, on every process. Roll every pod.
   Pools log in with whichever works.
2. Run `ensure-tenant-roles --rotate`. Every own login gets the new
   password. On MySQL 8.0.14+ the old one is kept. If a tenant fails, run it
   again: the old password still works. Plain `ensure-tenant-roles` keeps it too,
   while `_PREVIOUS` is set.
3. Unset `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` and roll every pod again.
4. Run `ensure-tenant-roles --discard-old`. It is refused while the previous
   secret is still set.

**A shared login is your choice.** A tenant on a URL that carries a login and
password, or on a `url_template` with a user, is shared: rustango never
changes it and never refuses to start for it. `--check` lists it as `shared`.
Move it with `--adopt` when you want isolation.

**MySQL and `log_bin_trust_function_creators`.** With binary logging on (the
MySQL 8 default), a login without `SUPER` cannot create triggers or functions.
`--adopt` refuses when it must recreate one, and `--check` reports it. Run
`SET PERSIST log_bin_trust_function_creators = ON` (or set it in the
parameter group), then adopt again.

**Run records.** `--adopt` and `--rotate-generation` are recorded runs. An
adopt keeps the original SQL of every view, routine, trigger and event it
recreates, and the old login's name, so a failed step is reported with the
object body and a re-run resumes from the record. Those bodies stay in the
registry with the run.

## 6. Purge a tenant

Console: the tenant's page, **Purge** (type the slug, tick **drop the
database**). CLI:

```bash
cargo run -- purge-tenant acme --confirm acme --purge-database
```

**Take a backup first.** A purge has no undo and makes no copy. It deletes:

- the tenant's schema or database, **also a database you made yourself** and
  only gave rustango the URL of;
- its sibling databases or schemas, if you use them (see below);
- its media files, when the app set `TenantPoolsConfig::with_media_storage`.
  Without it the files stay, and the command lists them.

To keep the data, use `drop-tenant`: it only switches the tenant off.

With a provisioning console the purge is a recorded run, followed live on its
run page; the CLI prints the same steps. Every refusal comes first, in
`check`, so a refused purge changes nothing:

- the tenant's URL no longer names the recorded database or login, for
  example after `edit-tenant --database-url` or `migrate-tenant-storage`.
  Nothing is dropped: put the URL back, or drop that database by hand and
  delete its `rustango_tenant_databases` row;
- another tenant's URL names the same database, or can't be read to rule
  it out (on MySQL and SQLite each one is checked by the live server and
  file, so an alias counts), or it is the registry's;
- another purge, password change, setup or storage move is running for the tenant;
- the admin does not own the database (Postgres: it was made by another
  admin), or may not drop the login (see
  [PostgreSQL notes](#postgresql-notes)); on MySQL it needs global `DROP`
  and `CREATE USER`;
- a session not opened by this tenant's pools is open in the database (an
  operator, a backup).

Then, in this order:

1. `deactivate`: the tenant is switched off.
2. `app_cleanup`: with [app setup](#9-app-setup-after-a-create), the app's
   `on_tenant_purged` hook. No server serves the tenant any more, and its
   database is still there. When an earlier purge stopped after the drop, the
   hook runs again and `t.pool()` is `None`: expect both.
3. `list_media`: the purge writes down which media files the tenant has. The
   list is kept with the run, because the rows that name the files go next.
4. `drop_database`, or `drop_schema` in schema mode: the tenant's own storage
   and its siblings. On Postgres the database first refuses new connections,
   then this tenant's own sessions on every pod are ended. A failed drop sets
   it back as it was; a crash in between leaves it refusing connections until
   the purge runs again.
5. `drop_app_databases`: the databases the app's `create_database` made. They
   pass the same checks as the tenant's own one before anything starts. If a
   setup stopped in the middle of making one, rustango cannot know whose it is:
   it stays, and the run and the report name it, so you can look and drop it.
6. `drop_login`: the database's own login.
7. `purge_media`: the files on the list are deleted. Only now, so a drop that
   fails never costs you a file. A long delete shows how far it is on the run
   page. When a disk fails five times in a row, or gives no answer, the purge
   does not try its other files and reports them.
8. `remove_org` and `delete_record`: the tenant's row and the database's record.

A retry after a failed step skips what is already gone. It also finds the media
list of the earlier run, so no file is forgotten when the process dies after
the drop. If the process was killed, its run still looks alive: a new purge is
refused until that run counts as dead, an hour after its last step. The refusal
tells you the time of that step and when to try again.

A media list belongs to one database or schema. Say a purge stopped with "in
use", and you then gave the tenant another database and its old one to somebody
else. A later purge does not touch the files of the old database: they are the
new owner's now. If an earlier purge did drop the old database, its files are
still not deleted, but reported, because you may have restored it from a backup
for another tenant.

**"… is in use".** Another session may hold a lock on the storage: an open
transaction, a backup, a migration. The purge waits for it about 15 seconds
(5 more than the servers need to notice that the tenant is off), then fails with
`… is in use: another session holds it open or locked`. Think of a meeting room:
you knock, wait a moment, and come back later. The thing it names is still
complete, and the tenant stays switched off. End the other session and run the same
purge again; it finishes the job.

What is gone at that moment? In code, the error tells you:

- `TenancyError::InUse`: nothing is gone. The database or schema, its siblings
  and the media files are all still there.
- `TenancyError::PurgeStopped`: something is gone already. The text names
  it, such as ``Already gone: database `acme` on server `main` ``, and
  `report` holds the same as fields: the siblings dropped, the files deleted,
  the files left. This happens on MySQL when a sibling is locked, and on every
  database when a step after the drop fails.

To find the session, look at `pg_stat_activity` and `pg_locks` on PostgreSQL, or
at `SHOW PROCESSLIST` on MySQL and MariaDB. The wait is only for the purge:
other connections keep their own setting.

SQLite deletes the tenant's file and its `-wal`, `-shm` and
`-journal` files.

A database the operator brought has no record. It is dropped through its own
URL on every backend: Postgres and MySQL drop the database, SQLite deletes the
file and its side files. The same refusals apply first: the registry's database,
one another tenant's URL names (checked on the live server or file), and, on
Postgres, a foreign session. The URL's login needs the right to drop it. An
in-memory SQLite database has nothing to drop.

**Sibling databases.** With
[`[tenancy.schema_aliases]`](schema-aliases.md#per-tenant-names-tenancyschema_aliases),
a purge also drops the siblings the rule gives the tenant: MySQL
`DROP DATABASE IF EXISTS`, Postgres schema mode `DROP SCHEMA … CASCADE`
(database mode: they go with the database). Only the siblings the tenant
claimed in `rustango_tenant_siblings` are dropped, before the tenant row; a
name the rule gives it that it has not claimed yet is claimed first. A shared
sibling is never claimed and never dropped. `check` refuses when another
tenant claimed one of them, when a claim names a shared or registry name,
or when the rule now gives another name than the one claimed; in schema
mode each sibling schema gets the same checks as the tenant's own (another
tenant's schema, objects outside it). Postgres drops the tenant's schema and
its siblings in one transaction: all of them go, or none. MySQL cannot do that. It drops
the tenant's own database first, then the siblings one by one. The
siblings of a brought MySQL database are dropped through the tenant's own
login. A recorded MySQL database's siblings are dropped by
the server's admin. MySQL drops them on one connection with
`FOREIGN_KEY_CHECKS = 0`: FKs between the tenant's database and its
siblings point both ways, so no drop order would pass the checks. The
report lists them in `siblings_dropped`. The claims
go in the transaction that removes the tenant row, so a failed purge keeps
them.

`migrate-tenant-storage` away from a recorded database deletes its record
with the move. The old database and its login stay on the server; the command
names both, to drop by hand once the new location is healthy. A tenant with
databases its app made (`create_database`) is refused: purge it, or keep it
on its server.

A purge drops only the app databases rustango really made. A record of one it
never made (the name was taken by a database that is not the tenant's) is
deleted, and the database is left alone. Sessions opened with
`ctx.database_url(..)` are ended first; on MySQL the tenant login's grant on
the database is taken back too.

## 7. Create a tenant from its name

Only the name is needed. rustango makes the rest:

| What | Made from | Example for `Café Ünïon` |
|---|---|---|
| Slug | the name: lowercase ASCII, accents dropped, other characters become `-`, 56 characters at most | `cafe-union` |
| A taken slug | `-2`, `-3` … up to `-99`, then 4 random characters | `cafe-union-2` |
| Host | `<slug>.<apex>`, when `run-server --apex`, `RUSTANGO_APEX_DOMAIN` or `[tenancy] apex_domain` is set | `cafe-union.example.com` |
| Storage | the default saved server (see below) | |
| Database name | `[tenancy.provision] database_name`, else the slug | `app_0a1b2c3d4e5f_web` |

A slug you give yourself still works, everywhere.

The name can have 255 characters. A longer one is refused before anything is
made.

Console: **Organizations → New tenant**. Type the name. The slug shows under
it; **Advanced** lets you type your own. **Test connection** shows the slug,
the database name, the server and the host the create would use. A double
click makes one tenant: the second send shows the first one's run.

CLI:

```bash
cargo run -- create-tenant "Café Ünïon"
cargo run -- create-tenant "Café Ünïon" --slug cafe   # your own slug
cargo run -- create-tenant acme --server main         # as before
```

A first argument that is a legal slug is the slug. Anything else is the
name. `--resume` needs the slug.

Webhook: send `display_name` and leave out `slug`. A retry of the same
`event_id` keeps the slug the first delivery made, while no other tenant has
taken it. If one has, the retry makes a new slug from the name.

A slug made from a name also skips a slug another create is still working
on, and names the database or schema checks refuse, such as `public` or
`postgres`: `Public` becomes `public-2`. When the host comes from the slug, it
also skips a slug whose host another tenant already has.

Two people can create "Acme" in the same second. Both get a tenant: the second
one's slug becomes `acme-2`, and the progress shows it. If you typed the slug
yourself, the second create is refused as taken and nothing of the first is
touched. In code, that is `TenancyError::Taken`.

Code: `ProvisionRequest::named("Café Ünïon")`.

**The default server.** A request that names no server uses:

1. `[tenancy.provision] default_server`, when set;
2. else the one active saved server of the registry's backend, when there is
   exactly one;
3. else, when no server of that backend is saved at all, schema mode on
   Postgres;
4. else the run stops with `NamingError::NoDefaultServer` (two servers
   saved and none picked) or `NamingError::NoServer`. It never quietly picks
   schema mode once a server is saved.

## 8. Database names: `[tenancy.provision]`

```toml
[tenancy.provision]
database_name = "app_{random:12}_web"   # the new database's name
default_server = "main"                  # optional, see above
```

| Placeholder | Becomes |
|---|---|
| `{slug}` | the slug |
| `{slug_underscored}` | the slug with `-` as `_` |
| `{random:N}` | N random lowercase hex characters, N from 1 to 32 |

The name is used for the database and for the tenant's login. Names may hold
lowercase letters, digits, `_` and `-`, and start and end with a letter or a
digit. A bad template stops the server at boot.

In code, `Cli::tenant_database_name(|req| …)` or
`Builder::tenant_database_name(|req| …)` returns the name; it wins over the
file. `TenantPools::tenant_database_name_template` takes a parsed
`DatabaseNameTemplate`.

- A random name that is taken, on the server or in the registry, is drawn
  again, up to five times.
- With [`[tenancy.schema_aliases]`](schema-aliases.md#per-tenant-names-tenancyschema_aliases),
  the name must match its `pattern`. The run checks this before it makes
  anything; **Test connection** shows the refusal. So a pattern
  `^(?P<prefix>app_[0-9a-f]{12})_web$` goes with
  `database_name = "app_{random:12}_web"`.
- The siblings the rule gives the tenant, its grants, its record, a rollback
  and a purge all use the real name, not the slug.

## 9. App setup after a create

An app often needs more than migrations before a tenant goes live: a second
database, a bucket, a queue, a row in another service. Give it a hook. It runs
on every create, from the console, the admin, the CLI and the webhook:

```rust
use rustango::tenancy::{ProvisionContext, StatusLine};

let app = rustango::server::Builder::new()
    // …
    .on_tenant_provisioned(|ctx: ProvisionContext| async move {
        // 1. A second database on the tenant's server. Recorded with the
        //    tenant: a failed run drops it, and so does a purge.
        let reports = ctx.create_database("{own}_reports").await?;

        // 2. Work in another service, as one line of the run's log.
        ctx.step("search_index", async {
            let id = search::create_index(ctx.org().slug.as_str()).await?;
            // Undo it if a later step fails.
            ctx.on_rollback(move || async move { search::delete_index(&id).await });
            Ok(())
        })
        .await?;
        Ok(())
    })
    .on_tenant_purged(|t| async move {
        // May run twice, when a purge stopped and you run it again.
        search::delete_index_of(&t.org().slug).await
    })
    .tenant_status(|s| async move {
        Ok(vec![StatusLine::new("search index", search::state_of(&s.org().slug).await?)])
    });
```

When it runs: after the migrations and the first admin, before the tenant goes
live. A hook that returns an error or panics fails the run: rustango runs the
`on_rollback` undos, newest first, drops the databases `create_database` made,
and then rolls back the tenant itself. If the tenant's database is gone but
its login cannot be dropped, the error says so. That tenant cannot be resumed:
purge it, then create it again. A failure's text is logged on the
server; the run shows a reference.

| `ProvisionContext` | |
|---|---|
| `org()` | the tenant, not live yet |
| `pool()` | the tenant's own database or schema, migrated |
| `first_admin()` | the first admin the run was asked for |
| `is_rerun()` | `true` on **Rerun setup** and on a resume |
| `database_name()` | the tenant's own database on its saved server |
| `step(name, fut)` | one line `app:<name>` in the run: started, then ok or failed |
| `create_database(name)` | a new database, granted to the tenant's login |
| `database_url(db)` | the URL of `db`, signed in as the tenant's login; holds a password |
| `on_rollback(f)` | undo for a failed run |

`create_database` names may hold `{own}` (the tenant's database), `{slug}`
and the named captures of the `[tenancy.schema_aliases]` pattern. It works
only for a tenant made on a saved server.

**Hooks run again.** **Rerun setup** on the tenant's console page or its
admin page, and a resumed run, call the hook on a live tenant. Make each step
safe to repeat: `create_database` returns a database the tenant already has,
grants the rights again, and makes it again when it is gone;
check before you make anything else. A rerun that fails undoes what it made
and leaves the tenant live.

**Long work: queue it.** The operator waits for the run. For work that takes
minutes (copying data, warming a cache), the hook queues a job and returns:

```rust
.on_tenant_provisioned(|ctx| async move {
    ctx.step("queue_import", async {
        jobs.enqueue(ImportJob { tenant: ctx.org().slug.clone() }).await?;
        Ok(())
    })
    .await
})
```

Show the job's progress with `tenant_status`: its lines show on the tenant's
console page and its admin page. The hook gets five seconds.

**The app's own first admin.** By default rustango creates the first admin
and hands over a set-password link. An app with its own users table does it
itself:

```rust
.on_first_admin(|req| async move {
    let user = my_users::create_owner(req.pool(), req.admin().email()).await?;
    Ok(rustango::tenancy::AppAdmin::new()
        .user_id(user.id)
        .set_password_link(my_users::invite_link(&user)))
})
```

The run shows the app's link once, as it shows its own. Without a link, the
console says the app sends its own invitation. A resumed run calls the hook
again with `req.is_rerun()` set: return the admin you made last time, do not
make a second one. The audit log gets an entry for the app's admin, as for
rustango's own.

## 10. The registry admin

With tenant provisioning on, the registry admin's **Organizations** page has
**New tenant**: the same name-only form, through the same provisioner. A
tenant's page has **Tenant actions**: its status lines, the databases the app
made, **Rerun setup** and **Purge**. They keep to the admin's row scope: a tenant
a user cannot see in the list is "not found" on these pages too. Your
permission hooks on `rustango_orgs` hold here as well, **New tenant** included.

| Page | Needs |
|---|---|
| New tenant | `rustango_orgs.add` |
| Tenant actions | `rustango_orgs.view` |
| Rerun setup | `rustango_orgs.change` |
| Purge | `rustango_orgs.delete` |

An app that mounts its own registry admin calls
`rustango::tenancy::provision::set_admin_provisioner` once at boot. The
generic **Add organization** form still writes a bare row and provisions
nothing.

**PgBouncer.** The admin login of a saved server, and the URL of a database you
brought, must reach PostgreSQL directly or through a pooler in session mode.
`DROP DATABASE` cannot run in a transaction, so its short `lock_timeout` is set
for the session. In transaction mode the pooler would hand that session, with
the setting, to somebody else.

## The secret key: backup and rotation

**Back up `RUSTANGO_SECRET_KEY` with the registry backup.** Without it no
sealed tenant URL or server password opens, and every tenant on a saved
server is unreachable until each URL is entered again.

To change the key:

1. Set `RUSTANGO_SECRET_KEY_PREVIOUS` to the old key and
   `RUSTANGO_SECRET_KEY` to the new one, on every process, and restart. The
   old key still opens what it sealed.
2. `cargo run -- reseal-tenant-secrets` lists what would change.
3. `cargo run -- reseal-tenant-secrets --apply` re-seals tenant URLs, server
   passwords, operator TOTP secrets, SSO client secrets and every model's
   `Cast<EncryptedString>` column (registry and tenants) with the new key.
4. Remove `RUSTANGO_SECRET_KEY_PREVIOUS` and restart.

The verb finds a sealed column from the field type the model derive saw:
`Cast<EncryptedString>` or `Option<Cast<EncryptedString>>`, written out. The
derive refuses any other spelling, such as a type alias, so no column is missed.
Each model needs a single-column primary key; a model without one is reported
as failed. A value neither key opens is reported and left alone.

Values sealed under a blank key before blank keys were refused still open
when `RUSTANGO_SECRET_KEY_PREVIOUS` is set and empty; re-seal them the same way.

## Backup and restore

A dump of a tenant database does not hold its login: Postgres roles and MySQL
users live outside any one database. To restore a tenant on another server:

- Postgres: restore the roles first (`pg_dumpall --roles-only`), or create the
  tenant's login, restore the database, and run `ensure-tenant-roles
  --tenant <slug>`, which grants it and sets its derived password.
- MySQL: restore the database, then `ensure-tenant-roles --tenant <slug>`.

Restore the registry together with its `rustango_tenant_databases` rows, and
point the saved server at the new host with `edit-db-server`.

## PostgreSQL notes

- **New databases copy `template1`.** Its encoding, locale and any objects or
  extensions in it reach every tenant. Keep `template1` in `UTF8`.
- **Extensions.** The tenant login has every right on its database but is not
  a superuser. It can `CREATE EXTENSION` for *trusted* extensions (`pgcrypto`,
  `citext`, `hstore`, `pg_trgm`, `uuid-ossp`, `unaccent`, `ltree` and others
  marked trusted). An untrusted one, such as PostGIS, must be installed by a
  superuser: in `template1` before the tenant is created, or in the tenant's
  database after.
- **Changing the admin login (PostgreSQL 16+).** A `CREATEROLE` login may
  alter or drop only roles it holds `ADMIN OPTION` on, and only the admin that
  created a tenant login holds it. After you switch a server to another admin,
  rotation and purge of older tenants are refused with the `GRANT … WITH ADMIN
  OPTION` to run. A purge also needs the admin to own the database (or be a
  superuser).
- **Ending sessions.** Tenant pools connect with
  `application_name=rustango-tenant:<id>`. A purge ends those sessions, which
  needs a superuser, membership in the tenant's role, or `pg_signal_backend`;
  without it the purge is refused while such sessions are open.

## MySQL notes

- The tenant login is `'<login>'@'%'`: it may connect from any host the
  server's network allows. Limit it with the network or the server's
  `bind-address`; per-host logins are not offered yet.
- Tenant databases are `utf8mb4` with the registry database's collation.
  Tenant pools set the connection collation to `utf8mb4_unicode_ci`; a
  `collation=` in the URL wins.
- **TLS is required on MySQL 8.** Each new tenant login uses
  `caching_sha2_password`, which rustango can only send over TLS. Save the
  server with `--tls prefer` or `require`. With `--tls disable`,
  `add-db-server`, `test-db-server` and the console warn, and creating a
  tenant fails when the new login signs in. MariaDB is not affected.
- Dual passwords need MySQL 8.0.14+; MariaDB rotates without them.
- Triggers and functions need `log_bin_trust_function_creators = ON` when
  binary logging is on; see [5](#5-a-tenants-own-login).
- With `[tenancy.schema_aliases]` tenant migrations create and migrate the
  sibling databases with the tenant's own login, so it needs `SELECT`,
  `INSERT`, `UPDATE`, `DELETE`, `CREATE`, `DROP`, `ALTER`, `INDEX` and
  `REFERENCES` on each, for example
  ``GRANT ALL ON `app\_0123456789ab\_dw`.* TO 'tenant'@'%'``. Grant the exact
  name: a prefix such as `` `app\_%` `` would also give this login every other
  tenant's siblings.
  `create-tenant` with `--database-url` checks this first and prints the
  `GRANT` for each sibling it may not use (a right held only through a role
  is not read). On a saved server, `create-tenant` claims and creates the
  siblings with the admin login and grants the new login those rights on
  each exact name (`_` escaped, so `app_a_dw` never covers `appxa_dw`),
  for the login's own account only. A sibling that exists already is
  refused. Any create refuses a tenant whose own or sibling name another
  tenant claimed, before anything is made.
  A hyphenated slug the rule matches is refused: a sibling name holds
  only lowercase letters, digits and `_`.
- Shared siblings (a name with no capture) that exist are granted
  `SELECT` only, to every tenant login: they hold unmanaged models, and every
  tenant sees the same rows. They are never created or dropped. A per-tenant
  sibling gets `SELECT`, `INSERT`, `UPDATE`, `DELETE` and the rest of the
  migrate rights above. Grants go to the login's `user@'%'` account only,
  and run again at each tenant run, on the names the tenant claimed.

## Changing the rule

Changing `[tenancy.schema_aliases]` for existing tenants is not supported:
the operator must not do it. The claims in `rustango_tenant_siblings` hold
the names each tenant was given, and a run whose names differ from them is
refused before it creates or grants anything; the error names the claimed and
the new name. Restore the rule. There is no command to accept new names.
Adding a map entry for a new logical name is fine: a name with no claim yet is
new. A purge refuses the same difference. The refusal is `SchemaAliasError::RuleChanged`.

A claim also holds the server's address. The address may change, say from an
IP to a host name, while the server stays the same. The next run logs in at
both addresses and updates the claims if it finds one server. If it cannot
prove that (the old address no longer answers, or another server does), it
refuses with the same error. Keep the old address working until every tenant
has run `migrate`.

## Names from stored data

An app may read a database or schema name from stored data, such as a
"source schema" setting. Pass it through
`rustango::sql::tenant_schema_strict(name, &pool)` before it goes into SQL:

- A `[tenancy.schema_aliases.map]` key gives the tenant's physical name.
- One of the tenant's own databases (its own, or a per-tenant sibling) is
  returned as it is.
- Anything else is refused with `SchemaAliasError::NotOwn`, whatever
  `no_tenant` says: another tenant's name, a shared name, a system database.
  A name with quotes, dots or backticks is refused as `InvalidName`.
- `rustango::sql::tenant_databases(&pool)` lists the tenant's own databases,
  its own first. Check a name against it when the data is saved.
- With no rule, the tenant's only own name is its database (Postgres schema
  mode: its schema), read from its pool.
- The source must name a tenant: its pool, `TenantConn`, `Tenant` or
  `TenantScope`. The registry, or a pool opened by hand, is refused.
  `tenant_schema_strict_on` and `tenant_databases_on` take a connection.
- SQLite is refused (`Unsupported`).

## Local development with Docker

The stock `postgres` image has no TLS, so save it with `--tls disable`.
`mysql:8` serves TLS with a self-signed certificate: `--tls require` works,
`verify-ca` needs that certificate. On MySQL use `root`: the generated
docker-compose's `rustango` login lacks the rights (see [Rights](#rights)).

```bash
docker run -d --name pg -e POSTGRES_PASSWORD=pw -p 5432:5432 postgres:16
cargo run -- add-db-server local --host 127.0.0.1 --port 5432 --user postgres --tls disable

docker run -d --name my -e MYSQL_ROOT_PASSWORD=pw -p 3306:3306 mysql:8
cargo run -- add-db-server local --host 127.0.0.1 --port 3306 --user root --tls require
```

Never use `--tls disable` for a server reached over a network you do not
control: the admin login can drop every database on it.
