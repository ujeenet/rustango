# Deploying on Kubernetes

This page is for running a rustango app on Kubernetes with migrations engine v2: who migrates, how probes see it,
and how a Job reads the exit codes. The behaviour here is covered by a test suite that runs real replicas against
PostgreSQL, MySQL and SQLite: several replicas booting at once, the migrating one killed or stopped in the middle of
a batch, wait mode, and a 20-tenant fleet whose boot is killed part way.

## Who runs migrations

There are three ways. Pick one per deploy.

| Way | How | Fits |
|---|---|---|
| Boot migrate | `[migrate] boot = "migrate"` (the default). Every pod runs `runserver`; one takes the migrate lock and migrates, the others wait. | Small apps, one Deployment, migrations that finish well inside the rollout deadline. |
| Job | A pre-deploy Job (a Helm `pre-upgrade` hook, an Argo CD `PreSync` hook, or a pipeline step) runs `manage dbmigrate apply`. Pods run with `boot = "wait"`. | Most production apps. Long data steps, a fleet of tenants, or a migrator login different from the app's. |
| initContainer | Each pod runs `manage dbmigrate apply` in an initContainer, then the app with `boot = "wait"` or `"off"`. | When you have no hook. Every new pod repeats the run; all but one find nothing to do. |

The Job needs a session of its own: set [`[migrate] database_url`](migrations-v2.md#migrate-settings) when the app
connects through a pooler in transaction mode. An engine v1 project switches first: see
[Switching from engine v1 to v2](migrations-v2-switch.md).

With boot migrate, a pod that loses the lock race waits as long as the holder's heartbeat is fresh. If the holder
is killed, a waiting pod takes over the run and resumes it from the unit it stopped at. No batch runs twice.

## Boot modes

`[migrate] boot` in `config/default.toml` (or `RUSTANGO__MIGRATE__BOOT`) tells `runserver` what to do:

| Mode | What boot does |
|---|---|
| `"migrate"` | Applies pending migrations, then opens. |
| `"wait"` | Never migrates. Answers `/health` 200 and `/ready` 503 until the database holds every migration of this binary, then opens. It also waits for each configured database a `database` file targets and, under tenancy, for the registry and every tenant. |
| `"off"` | Neither migrates nor waits. |

```toml
[migrate]
engine = "v2"                # a missing migrations dir refuses boot instead of running engine v1
boot = "wait"
boot_stale_after_secs = 120  # a waiter gives up on a holder whose heartbeat is older
fleet_parallel = 4           # tenancy: tenants migrated at once at boot
```

See [manage.md](manage.md#runserver--run-server) for the details and [migrations-v2.md](migrations-v2.md#boot-modes)
for the engine side.

## Probes

An engine v2 server binds before it migrates. Until boot is done, `/health` answers 200, and `/ready` and every
other route answer 503 with `Retry-After`. Mount both with `Cli::with_health()`.

- **Liveness:** `/health`. It stays 200 while the pod migrates or waits, so a long migration is never restarted.
- **Readiness:** `/ready`. The Service sends no traffic to a pod that is still migrating or waiting.
- **Startup:** not needed for migrations, since `/health` answers from the start.

```yaml
livenessProbe:
  httpGet: { path: /health, port: 8080 }
  periodSeconds: 10
readinessProbe:
  httpGet: { path: /ready, port: 8080 }
  periodSeconds: 5
```

A pod that runs only `run-workers` has no web port. Start it with `--probe-addr 0.0.0.0:8081` and probe that
port the same way: see [Probes for `run-workers`](jobs.md#probes-for-run-workers).

A rollout waits for `/ready`. If migrations can take longer than the Deployment's `progressDeadlineSeconds`
(600 s by default), raise it, or Kubernetes marks the rollout failed while the pod is still working. `helm upgrade
--wait` has its own `--timeout` (5 min by default). A pre-upgrade hook Job runs before that clock starts, which is
one reason to move long migrations into a Job.

On SIGTERM the server stops accepting, gives open requests `[server] shutdown_timeout_secs` (20 s), waits up to 5 s
for permits to be freed, stops the scheduler and the job queue, and exits. The Kubernetes default of 30 s is too
short for all of that with a `preStop` sleep: set `terminationGracePeriodSeconds: 60`. The steps and their limits
are in [Shutdown](manage.md#shutdown).

## Expand, then contract

A rolling deploy runs old and new pods side by side. So a release that changes a column ships two files: an
`expand` file the old code can live with (add the new column, backfill it), and a `contract` file that removes
what only the old code used. Ship the contract file one release later, after no old pod is left.

Boot migrate does not know which release your old pods run. The first new pod applies every pending file,
contract files included, while old pods still serve. If both files ship in one release, the old pods break.

- With boot migrate, never ship the contract file in the release that needs its expand file.
- With a Job on a single database, run `dbmigrate apply <expand id>` before the rollout and `dbmigrate apply`
  after it.
- Under tenancy, `dbmigrate apply --phase expand` stops before the first contract file; a plain `apply` runs
  contract files only after every tenant reached its expand head.

See [migrations-v2.md](migrations-v2.md#single-database-expand-then-contract).

## Exit codes

`manage dbmigrate apply`, `down`, the fleet and a boot that fails exit with one code per outcome. Your `main` must
return `rustango::manage::exit_code(&*e)`, as a generated project does; a `main` that returns `ExitCode::FAILURE`
exits 1 for everything.

| Code | Meaning | Job |
|---|---|---|
| 0 | Everything applied. | Done. |
| 1 | Another error: a failed data step, a lost connection. | Retry a few times, then page. |
| 65 | Refused or invalid input: a mistyped flag, an edited applied file, drift, a missing migrations dir. A rerun changes nothing. | Do not retry. Fix and redeploy. |
| 69 | The migrate lock was lost, a wait for it timed out, or its holder hung. | Retry. |
| 75 | Stopped with work pending: SIGTERM, `--max-duration`, `max_batches_per_run`. The next run resumes. | Retry. |

The classes are `rustango::migrate::MigrateExit` values; see [Exit codes](migrations-v2.md#exit-codes). After the
0.95.0 upgrade the Job also applies the system step `rustango_tenancy_role_managed`; run
`manage adopt-role <tenant> <name>` for each role your seeds name once it finishes.

A Job's `backoffLimit` counts every failure the same way. Use a `podFailurePolicy` so a refusal fails the Job at
once and the other codes use the retries:

```yaml
apiVersion: batch/v1
kind: Job
metadata:
  name: migrate
  annotations:
    helm.sh/hook: pre-upgrade,pre-install
spec:
  backoffLimit: 6
  podFailurePolicy:
    rules:
      - action: FailJob
        onExitCodes: { operator: In, values: [65] }
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: migrate
          image: registry.example.com/shop:1.4.0
          args: ["dbmigrate", "apply", "--max-duration", "900"]
          env:
            - { name: DB_DRIVER, value: postgres }
            - { name: DB_HOST, value: shop-db-direct }
            - { name: DB_USER, value: shop }
            - { name: DB_NAME, value: shop }
            - name: DB_PASSWORD
              valueFrom: { secretKeyRef: { name: shop-db, key: password } }
```

`--max-duration` makes a long backfill stop cleanly between batches with 75, and the next attempt resumes it.

## PgBouncer

The migrate lock is a session lock (PostgreSQL advisory lock, MySQL `GET_LOCK`), and a run keeps session settings
such as `statement_timeout`. PgBouncer in transaction or statement pooling mode hands each transaction to another
server connection, so neither holds. Point the migrator at the database directly:

- Give the Job its own `DB_HOST` that bypasses PgBouncer (a `DATABASE_URL` in the Job loses to a complete `DB_*` set it shares with the pods), and run the pods with `boot = "wait"`.
- With boot migrate, the pods migrate on their own URL, so it must be direct or go through PgBouncer in session mode.
- Purging a tenant sets `lock_timeout` for the session around `DROP DATABASE`. Give saved database servers, and the
  URLs of databases you brought, a direct address too. See
  [Purge a tenant](tenant-databases.md#6-purge-a-tenant).

## TCP keepalive

A migrator whose connection dies silently (a node gone, a NAT entry dropped) keeps its lock on the server until the
server notices the dead socket. Waiters keep waiting while its heartbeat stays fresh, then give up after
`boot_stale_after_secs`. Let the server notice sooner:

- PostgreSQL: `tcp_keepalives_idle = 60`, `tcp_keepalives_interval = 10`, `tcp_keepalives_count = 6`.
- MySQL: a lower `wait_timeout` for the migrator login, or keepalive sysctls on the database host.
- Load balancers and proxies between the pod and the database often drop idle connections after a few minutes:
  set their idle timeout above the longest unit you run.

## Statement timeouts

A schema unit runs with no statement timeout (PostgreSQL `statement_timeout = 0`, MySQL `max_execution_time = 0`),
so a role or database default does not kill a long index build. A data step's statement runs at most 300 s; batch
it if it needs longer. Each unit waits at most `[migrate] table_lock_timeout_secs` (5 s) for a table lock, then the
run stops and the next one resumes. See [migrations-v2.md](migrations-v2.md#statement-timeouts).

## Fleet rollouts

Under tenancy, a run migrates the registry, then every tenant, under one fleet lock.

- `dbmigrate apply --parallel K` migrates K tenants at once; at boot, `[migrate] fleet_parallel`. Each tenant in
  flight holds about three connections, so size the database for it.
- `--canary a,b` (boot: `fleet_canaries`) migrates those tenants first; a failure there stops the fleet.
- `--max-failures N` and `--fail-fast` bound how far a bad release spreads.
- A failed tenant answers 503 until a run applies it; the others serve.
- A killed run leaves its fleet record `running`. The next run with the same plan resumes it; the tenants done stay
  done.

A fleet of many tenants rarely fits a rollout deadline. Run it as a Job and the pods with `boot = "wait"`.

## Read-only filesystems

Boot creates no directory and writes nothing next to the binary, so `readOnlyRootFilesystem: true` works. Ship the
migration files in the image, or embed them with `embed_migrations!` and run them with `migrate_embedded_v2`
([migrations-v2.md](migrations-v2.md#embedding)). If the migrations dir is missing while the database holds an
engine v2 ledger, boot refuses with 65 instead of running engine v1. SQLite needs a writable volume for the
database, its lock files and its heartbeat file.
