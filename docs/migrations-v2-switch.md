# Switching from engine v1 to v2

Engine v2 is the recommended engine; see [why engine v2](migrations-v2.md#why-engine-v2). Engine v1
(`manage migrate`, `makemigrations`) is frozen at 1.0: bug fixes only, no new features. A project switches once, with
`manage dbmigrate adopt`.

## Before you start

- **Backend.** Engine v2 runs on PostgreSQL 11+, SQLite and MySQL 8.0.16+. A MariaDB server is refused by every verb,
  `adopt` included, before anything is written. A MariaDB project stays on engine v1.
- **Every database at the v1 head.** Run `manage migrate` with the last engine v1 release you ran (under tenancy,
  `migrate-registry` and `migrate-tenants` too). It changes nothing on a database already at that head. It also
  repairs framework foreign keys that releases before 0.61.4 created without `ON DELETE CASCADE`; that matters only
  for a database whose system chain began before 0.61.4.
- **One leaf per app.** `adopt` refuses an app with two leaf migrations. Merge them first.
- **Commit your work.** `adopt` deletes the v1 files; git keeps them.

A database whose project files or framework tables are behind the head is refused before anything is written.
Migrate it with `manage migrate` from the commit before `adopt`, then apply again.

## Steps

1. Run `manage dbmigrate adopt` once and commit the result. It writes one checkpoint per app folder and target,
   from the last v1 snapshot, and deletes the v1 files there.
2. Read what it lists. Engine v1 data ops and callbacks are dropped: they do not run on a fresh install after the
   switch. Move any you still need into a [Rust data step](migrations-v2-data-steps.md).
3. Run `manage dbmigrate check`, then `manage dbmigrate apply` on each database.
4. Deploy. In CI, run `manage dbmigrate check --offline` and `manage dbmigrate make --check`.

If a database differs from the checkpoint, `apply` refuses. Fix the difference, or record the checkpoint anyway
with `apply --accept-drift <reason>`. `check --drift` shows the difference first.

## Under tenancy

Run `apply` once: it covers the registry and every tenant, as any fleet run does (see
[Under tenancy](migrations-v2.md#under-tenancy)). The engine v1 verbs (`migrate`, `migrate-tenants`,
`migrate-registry`, `downgrade`) then refuse the project and name the `dbmigrate` verb. A tenant behind the v1
head is refused before it is written, as above.

After a 0.95.0 upgrade the run also applies the system step `rustango_tenancy_role_managed`. Then mark each role your
seeds and SSO role maps name with `manage adopt-role <tenant> <name>`. See
[System steps](migrations-v2.md#system-steps).

## Limits

- The switch is one way. A v2 rollback stops at the adopt checkpoint.
- The `system/migrations` folder and the v1 ledger table stay as they were. Engine v2 does not read them.
- Mixing the engines on one project is refused.
- Names and defaults in the checkpoint are written as engine v1 rendered them on the connected backend. For other
  backends, check them with `manage dbmigrate check --backends pg,mysql,sqlite`.

## Kubernetes

Replace the old migrate step with `manage dbmigrate apply` and set `[migrate] boot = "wait"`. See
[Deploying on Kubernetes](deploying-kubernetes.md).
