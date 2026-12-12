# Migrations v2 hands-on test runbook

Run M01–M07 against the actual CLI on each backend listed for the case. M08 adds topology and HTTP checks. M09 uses the release artifacts and a representative copy of application data. For every run record the commit, app build, server version, topology, commands, exit codes and before/after evidence. Redact credentials from shared evidence. Mark a case blocked if its required backend, legacy build or topology is unavailable. [Test matrix](migrations-v2-test-matrix.md)

## Set up an isolated lab

Run commands in a Bash or Zsh session. Build from the repository root, then work in a fresh temporary directory and database for each case. Use a private local test server or disposable staging database. These cases intentionally change schema, interrupt processes and roll back migrations.

For the native ARM64 lane, check `uname -m` and the host in `rustc -vV`. Start each Docker database with `--platform linux/arm64` and check that `uname -m` inside the container reports `aarch64`.

```sh
QA_REPO="$PWD"
cargo build --locked -p rustango --example migration_v2_lab \
  --no-default-features --features postgres,mysql,sqlite,tenancy,config,manage
QA_BIN="$(cd "${CARGO_TARGET_DIR:-$QA_REPO/target}" && pwd)/debug/examples/migration_v2_lab"
QA_FIXTURE="$QA_REPO/crates/rustango/tests/fixtures/migration_v2_lab/migrations"
QA_WORK="$(mktemp -d /tmp/rustango-mv2-qa.XXXXXXXX)"
mkdir "$QA_WORK/migrations" "$QA_WORK/evidence"
cp "$QA_FIXTURE"/*.json "$QA_WORK/migrations/"
export RUSTANGO_ENV=dev
unset MIGRATION_V2_LAB_TENANCY
cd "$QA_WORK"
```

Pick one backend. SQLite uses a new file. For PostgreSQL and MySQL, create a new empty database on your lab server and set the matching connection variables. The repository's [Docker Compose services](../docker-compose.yml) provide local development servers on ports 5432 and 3406.

```sh
# SQLite
QA_BACKEND=sqlite
QA_SQLITE="$QA_WORK/qa.sqlite3"
export DATABASE_URL="sqlite://$QA_SQLITE?mode=rwc"

# PostgreSQL. Set DATABASE_URL to the disposable PostgreSQL database and run:
# QA_BACKEND=postgres

# MySQL. Set DATABASE_URL to the disposable MySQL database and run:
# QA_BACKEND=mysql
# QA_MYSQL_HOST=127.0.0.1 QA_MYSQL_PORT=3406 QA_MYSQL_USER=rustango
# QA_MYSQL_DB=<disposable database name>
# Configure authentication in your local MySQL client settings.
```

Define helpers for the native SQL client and real CLI. Check the server version and database identity before using the helpers. Keep the CLI and client on the same database.

```sh
qa() { "$QA_BIN" dbmigrate "$@"; }
qa_sql() {
  case "$QA_BACKEND" in
    sqlite) sqlite3 -bail -batch -noheader -cmd '.timeout 3000' "$QA_SQLITE" "$1" ;;
    postgres) psql "$DATABASE_URL" -XAtq -v ON_ERROR_STOP=1 -c "$1" ;;
    mysql) mysql --host="$QA_MYSQL_HOST" --port="$QA_MYSQL_PORT" \
      --user="$QA_MYSQL_USER" --database="$QA_MYSQL_DB" -NB -e "$1" ;;
  esac
}
qa_catalog() {
  case "$QA_BACKEND" in
    sqlite) qa_sql "SELECT type, name, sql FROM sqlite_schema ORDER BY type, name" ;;
    postgres) qa_sql "SELECT schemaname, tablename FROM pg_tables WHERE schemaname='public' ORDER BY 2" ;;
    mysql) qa_sql "SELECT table_name, table_type FROM information_schema.tables
                    WHERE table_schema=DATABASE() ORDER BY 1" ;;
  esac
}
qa_ledger() {
  qa_sql "SELECT app,id,seq,checksum,state,pos,started_unit,run_id,error_class
          FROM __rustango_migrations_v2 ORDER BY seq"
}
qa_events() {
  qa_sql "SELECT app,mig,kind,run_id,reason FROM __rustango_migrations_v2_events ORDER BY id"
}
qa_seed() {
  qa_sql "INSERT INTO qa_items (id,label,amount,legacy_code)
          VALUES (1,'first',5,'keep-1'),(3,'middle',9,'keep-3'),(8,'last',13,'keep-8')"
}
qa_seed_many() {
  printf '%s\n' 'INSERT INTO qa_items (id,label,amount,legacy_code) VALUES' > seed.sql
  for i in $(seq 1 80); do
    if [ "$i" -lt 80 ]; then suffix=,; else suffix=';'; fi
    printf "(%s, 'label-%s', %s, 'keep-%s')%s\n" "$i" "$i" "$i" "$i" "$suffix" >> seed.sql
  done
  qa_sql "$(cat seed.sql)"
}
qa_wrong_scores() {
  qa_sql "SELECT COUNT(*) FROM qa_items WHERE score IS NULL OR score <> amount + 10"
}
qa_wait_for_batches() {
  for i in $(seq 1 100); do
    moved="$(qa_sql "SELECT COUNT(*) FROM qa_items WHERE score IS NOT NULL")" || return 1
    if [ "$moved" -ge 3 ] && [ "$moved" -lt 80 ]; then return 0; fi
    sleep 0.1
  done
  return 1
}
```

For column/type/constraint evidence, use `\d+ qa_items` in `psql`, `SHOW CREATE TABLE qa_items` in MySQL or `.schema qa_items` in `sqlite3`. For schema comparisons use the native catalog or sorted schema exports for the named objects. The PostgreSQL and MySQL `qa_catalog` helper lists table names only.

## M01 · Fresh install, planning and no-op reapply

Run on PostgreSQL, MySQL and SQLite. On the fresh database:

```sh
qa_catalog > evidence/M01-empty.catalog
qa check --offline --backends pg,mysql,sqlite
qa status
qa sql project:0001_initial --dialect all
qa apply --plan > evidence/M01-plan.txt
qa_catalog > evidence/M01-planned.catalog
diff -u evidence/M01-empty.catalog evidence/M01-planned.catalog
qa apply
qa status
qa check --drift
qa_sql 'SELECT COUNT(*) FROM qa_items' > evidence/M01-row-count.txt
qa_sql "SELECT COUNT(*)
        FROM __rustango_migrations_v2_events
        WHERE mig='0003_backfill' AND kind='batch'" > evidence/M01-backfill-count.txt
qa_ledger > evidence/M01-applied.ledger
qa_events > evidence/M01-applied.events
qa apply
qa_ledger > evidence/M01-repeat.ledger
qa_events > evidence/M01-repeat.events
diff -u evidence/M01-applied.ledger evidence/M01-repeat.ledger
diff -u evidence/M01-applied.events evidence/M01-repeat.events
```

Pass when the plan creates no tables or ledger, the application table matches the contracted definition in the native catalog, and all four fixture files are applied once. `qa_items.score` is required and `legacy_code` is absent. The fresh install has zero item rows and no committed backfill batches because the fixture marks the step `on_fresh: "skip"`. Drift exits zero and the second apply is a no-op. Capture the schema, the item row count and the complete project ledger. Check that an unknown migration ID and an unsupported flag both exit nonzero and preserve those snapshots.

**Fresh-install check.** Keep `0001_initial` and `0002_expand`, move the contract file outside `migrations`, and add a reversible `0003_seed` migration that inserts `(id, label, amount, legacy_code) = (1, 'seeded', 5, 'keep')`. Rename the backfill to `0004_backfill`, update its ID and parent, and keep `on_fresh: "skip"`. A full `qa apply` on an empty database must leave the row's score NULL, and the events must show no backfill batches. `qa down 1` must keep the score, and the next `qa apply` must set it to `15`. Repeat from empty with a full apply interrupted before the backfill starts: the retry keeps the fresh-install skip.

## M02 · Switch a legacy database and compare a fresh v2 install

Use a disposable copy of a real v1 project to validate deployed history. For a small standalone case, start with a clean lab directory and database. Create the files below in `$QA_WORK/v1/migrations` instead of the standard fixture, then copy the whole v1 directory to `$QA_WORK/adopted`.

```sh
mkdir -p "$QA_WORK/v1/migrations"
cat > "$QA_WORK/v1/migrations/0001_legacy.json" <<'JSON'
{
  "name": "0001_legacy",
  "created_at": "",
  "snapshot": {
    "tables": [{
      "name": "qa_legacy",
      "model": "QaLegacy",
      "fields": [
        {"name": "id", "column": "id", "ty": "i64", "primary_key": true, "nullable": false},
        {"name": "label", "column": "label", "ty": "string", "max_length": 64, "nullable": false, "primary_key": false}
      ]
    }],
    "indexes": []
  },
  "forward": [{"schema": {"CreateTable": "qa_legacy"}}]
}
JSON
cat > "$QA_WORK/v1/migrations/0002_tag.json" <<'JSON'
{
  "name": "0002_tag",
  "prev": "0001_legacy",
  "created_at": "",
  "snapshot": {
    "tables": [{
      "name": "qa_legacy",
      "model": "QaLegacy",
      "fields": [
        {"name": "id", "column": "id", "ty": "i64", "primary_key": true, "nullable": false},
        {"name": "label", "column": "label", "ty": "string", "max_length": 64, "nullable": false, "primary_key": false},
        {"name": "tag", "column": "tag", "ty": "string", "max_length": 32, "nullable": true, "primary_key": false}
      ]
    }],
    "indexes": []
  },
  "forward": [{"schema": {"AddColumn": {"table": "qa_legacy", "column": "tag"}}}]
}
JSON
cp -R "$QA_WORK/v1" "$QA_WORK/adopted"
(cd "$QA_WORK/v1" && "$QA_BIN" migrate 0001_legacy)
qa_sql "INSERT INTO qa_legacy (id,label) VALUES (1,'legacy-row')"
(cd "$QA_WORK/adopted" && qa adopt)
(cd "$QA_WORK/adopted" && qa apply)
```

The last apply is expected to fail because the v1 database is behind. Capture its diagnostic and compare the table definitions and rows before and after. The database should have no new v2 ledger, and the adopted working directory should contain its checkpoint in place of the v1 files. Complete the v1 chain from the untouched v1 directory and then repeat the switch.

```sh
(cd "$QA_WORK/v1" && "$QA_BIN" migrate)
qa_sql "UPDATE qa_legacy SET tag='v1-head' WHERE id=1"
qa_sql "SELECT id,label,tag FROM qa_legacy ORDER BY id" > evidence/M02-before.rows
(cd "$QA_WORK/adopted" && qa apply --plan)
(cd "$QA_WORK/adopted" && qa apply)
qa_sql "SELECT id,label,tag FROM qa_legacy ORDER BY id" > evidence/M02-after.rows
diff -u evidence/M02-before.rows evidence/M02-after.rows
(cd "$QA_WORK/adopted" && qa check --drift)
(cd "$QA_WORK/adopted" && qa down 100 --plan)
(cd "$QA_WORK/v1" && "$QA_BIN" migrate)
```

Pass when the successful switch records an adopted checkpoint and preserves application rows and schema semantics. Allow for documented MySQL changes to framework constraint names. The last two commands should both refuse. The downgrade reports the adoption floor, and the candidate's v1 command identifies the database as switched to v2. Apply the checkpoint to another empty database and compare its native application table definitions with the adopted database. Locally applied v1 data steps can account for row differences on fresh install. On the release's actual legacy fixture, include the oldest supported release with affected framework foreign keys and capture the v1 head upgrade before `adopt`.

## M03 · Detect schema drift and refuse edited history

Run on all three backends. Start with the standard fixture and apply through `project:0001_initial`. Seed the three rows. Capture `qa_ledger`, `qa_events` and native table definitions.

```sh
qa apply project:0001_initial
qa_seed
qa_sql 'ALTER TABLE qa_items ADD COLUMN qa_stray BIGINT'
qa check --drift
qa_sql 'ALTER TABLE qa_items DROP COLUMN qa_stray'
qa check --drift

cp migrations/0001_initial.json evidence/M03-original.json
python3 - <<'PY'
import json
from pathlib import Path

path = Path("migrations/0001_initial.json")
migration = json.loads(path.read_text())
label = next(field for op in migration["operations"] if op["op"] == "create_table"
             for field in op["table"]["fields"] if field["column"] == "label")
label["max_length"] += 1
path.write_text(json.dumps(migration, indent=2) + "\n")
PY
qa apply
cp evidence/M03-original.json migrations/0001_initial.json
qa apply project:0002_expand
qa check --drift
```

Pass when the first drift report exits nonzero, identifies the stray column and leaves the database untouched. The next drift check exits zero after repair. The apply with the edited file must fail with a checksum or changed-file diagnostic and leave the expand column absent. Before restoring the file compare ledger, events and rows to the initial snapshot. The repaired apply adds `score` without changing existing rows. Repeat on a separate database with a malformed pending file to prove validation and apply both refuse before writes. For supported application versions on MariaDB, repeat `dbmigrate apply` and `dbmigrate adopt` against a disposable MariaDB database and verify the refusal leaves its schema and migration files unchanged.

## M04 · Stop and resume real backfills

Run on all three backends. Use a fresh database per stop variant. Start by applying the initial file, seeding before expand, and applying expand.

```sh
qa apply project:0001_initial
qa_seed
qa apply project:0002_expand
qa apply project:0003_backfill --max-duration 0
qa_ledger
qa_sql "SELECT id,label,amount,score FROM qa_items ORDER BY id"
qa_sql "SELECT op_index,effect_hi,done_hi,rows_done,batches,direction
        FROM __rustango_migrations_v2_progress WHERE id='0003_backfill'"
qa apply project:0003_backfill
qa_wrong_scores
qa_events
```

Pass when the time-budget run reports a stop, commits exactly one batch, and leaves the backfill resumable. This intentional time stop exits zero. The resumed run finishes with scores `15,19,23` at IDs `1,3,8`. Three batch events and one applied event are expected for `0003_backfill`. A duplicated or missed batch changes a score.

Repeat with a fresh database and `qa_seed_many` for each signal. Start the binary directly so the PID is that of the Rust process. The fixture sleeps between batches to let you observe a partial run.

```sh
qa apply project:0001_initial
qa_seed_many
qa apply project:0002_expand
"$QA_BIN" dbmigrate apply project:0003_backfill > evidence/M04-worker.log 2>&1 &
QA_PID=$!
# Run this once with TERM and again from a new database with KILL.
if qa_wait_for_batches; then kill -TERM "$QA_PID"; fi
wait "$QA_PID"
qa status
qa_ledger
qa_sql "SELECT COUNT(*) FROM qa_items WHERE score IS NOT NULL"
qa apply project:0003_backfill
qa_wrong_scores
qa_sql "SELECT COUNT(*) FROM __rustango_migrations_v2_events
        WHERE mig='0003_backfill' AND kind='batch'"
```

Capture the nonzero wait status immediately. For TERM, expect a graceful stop after a unit in flight, `error_class='stopped'` and a `stopped` event. For KILL, expect a `running` ledger row and partial progress. In both cases prove partial progress before resuming, `qa_wrong_scores` returns `0`, and the total is 80 committed batches after resume. If the signal missed the partial window, repeat the case. As a separate transaction boundary check, arrange for a late row in a multi-row batch to violate a native check or trigger and verify that none of that batch's writes or progress persisted. Earlier batches remain committed. Correct the blocking data or remove the test trigger and retry the same file.

## M05 · Observe MySQL's DDL commit before the ledger advance

Use a fresh MySQL database and MySQL 8.0. Keep only `0001_initial.json` in the scratch migration directory, apply it and seed rows. Hold the rest of the original fixture outside `migrations` for this case.

```sh
mkdir "$QA_WORK/held"
mv migrations/000[234]_*.json "$QA_WORK/held/"
qa apply
qa_seed
cat > migrations/0002_gate.json <<'JSON'
{
  "engine": 2, "format": 1, "id": "0002_gate", "app": "project", "target": "tenant",
  "parents": ["0001_initial"],
  "operations": [{
    "op": "create_table", "v": 1,
    "table": {"name": "qa_ddl_gate", "scope": "tenant", "fields": [
      {"column": "id", "ty": "i64", "primary_key": true, "nullable": false},
      {"column": "payload", "ty": "i64", "nullable": false}
    ]}
  }]
}
JSON
qa apply
cat > migrations/0003_index_pair.json <<'JSON'
{
  "engine": 2, "format": 1, "id": "0003_index_pair", "app": "project", "target": "tenant",
  "parents": ["0002_gate"],
  "operations": [
    {"op": "add_index", "v": 1, "table": "qa_items",
     "name": "qa_first_idx", "columns": ["label"]},
    {"op": "add_index", "v": 1, "table": "qa_ddl_gate",
     "name": "qa_second_idx", "columns": ["payload"]}
  ]
}
JSON
qa apply --plan
```

1. In a separate MySQL client connected to this lab database, hold a metadata lock on the second table with `START TRANSACTION; SELECT * FROM qa_ddl_gate;`. Leave the client and transaction open.
2. In the lab shell, start the CLI and run the loop below to suspend it as soon as MySQL reports the second statement waiting. It captures the process list. The first index should exist and the ledger should contain a started unit.
3. With the local migration process stopped, immediately run `COMMIT;` in the lock-holding SQL client. Confirm the physical second index exists with `SHOW INDEX FROM qa_ddl_gate`. The CLI is paused, so the ledger still shows the started unit.
4. End the paused CLI with `kill -KILL "$QA_PID"` and reap it with `wait "$QA_PID"`. Before retrying, verify both physical indexes remain. Run `qa apply`, `qa status`, and `qa check --drift`. Check both index definitions, rows and events. The apply should resume by probing the already committed unit and record one final application of `0003_index_pair`. Verify a further apply changes neither ledger nor data.
5. Repeat on another fresh database for the other recovery branch. With the metadata lock still held in step 2, stop and kill the CLI. Record the waiting thread ID, database and statement from `SHOW FULL PROCESSLIST`. If the waiting session persists, run `KILL CONNECTION <thread-id>` for that verified scratch DDL connection and confirm it has ended before releasing the lock. Capture the first index present and the second index absent before retry. A correct resume runs only the missing unit.
6. For a restart drill, repeat through step 4 up to the first retry, then restart the disposable MySQL server with its data directory intact. Verify the same server UUID and a new start time. Confirm the previous session is gone, resume, and compare the final state with the no-restart drill.

```sh
"$QA_BIN" dbmigrate apply > evidence/M05-worker.log 2>&1 &
QA_PID=$!
for attempt in $(seq 1 30); do
  QA_DDL_TID="$(qa_sql "SELECT ID FROM information_schema.PROCESSLIST
    WHERE DB=DATABASE() AND ID<>CONNECTION_ID()
      AND STATE='Waiting for table metadata lock'
      AND INFO LIKE '%qa_second_idx%' LIMIT 1")"
  if [ -n "$QA_DDL_TID" ]; then
    kill -STOP "$QA_PID"
    qa_sql 'SHOW FULL PROCESSLIST' > evidence/M05-waiting.processlist
    printf 'Paused CLI PID %s with DDL thread %s waiting\n' "$QA_PID" "$QA_DDL_TID"
    break
  fi
  sleep 0.1
done
```

Keep `SHOW FULL PROCESSLIST`, the ledgers and physical index definitions as evidence. Metadata lock waits are bounded by migration timeouts. If the lock wait expires before you capture the intended state, release the blocker and start the case again with a fresh database. For a release deployed across MySQL failover, also promote the disposable replica while a physical DDL unit is in flight, verify the old primary identity refusal, and reconcile both servers before using `--accept-failover <reason>`. Capture the approval event and prove a healthy unrelated connection is untouched.

## M06 · Expand, contract, rollback and reapply

Run on all three backends. The pre-contract insert simulates an older application's write. The post-contract insert simulates a newer one and leaves no value in the archive for the old required column.

```sh
qa apply project:0001_initial
qa_seed
qa apply project:0002_expand
qa_sql "INSERT INTO qa_items (id,label,amount,legacy_code)
        VALUES (10,'during-expand',4,'keep-10')"
qa apply project:0003_backfill
qa_sql "SELECT id,label,amount,legacy_code FROM qa_items ORDER BY id" > evidence/M06-before.rows
qa apply --plan
qa apply
qa_sql "INSERT INTO qa_items (id,label,amount,score) VALUES (11,'after-contract',6,16)"
qa_ledger > evidence/M06-blocker.ledger
qa_events > evidence/M06-blocker.events
qa down --to project:0001_initial --plan
qa down --to project:0001_initial
```

The last two commands should exit nonzero and identify the missing archived value. Verify both refusals leave the table shape, rows, events and ledger unchanged. On this scratch database remove only the deliberate blocker, then run:

```sh
qa_sql 'DELETE FROM qa_items WHERE id=11'
qa down --to project:0001_initial --plan
qa down --to project:0001_initial
qa_sql "SELECT id,label,amount,legacy_code FROM qa_items ORDER BY id" > evidence/M06-after.rows
diff -u evidence/M06-before.rows evidence/M06-after.rows
qa check --drift
qa apply
qa_wrong_scores
qa check --drift
```

Pass when the old schema, all four archived values and every fixture row return, including the row inserted during expand. `score` should be absent after down and correct after reapply. With the actual release, smoke-test old and new binaries against the expand head, then test the new binary against the contract head. Include a representative read and write from each compatible app version.

When the release includes a squash, use a separate work copy. Create a checkpoint with `qa squash <app> <root>..<tip>` and test three databases at once: one at the old tip, one part-way through the replaced chain and one empty. Capture each project ledger and compare its application schema against the unsquashed head. The old tip should record the marker without replaying DDL. The partial database should finish missing migrations while the originals are still on disk. Verify `squash --prune <checkpoint>` refuses while a database it checks still needs the checkpoint. After it succeeds across the supported fleet, verify apply on a restored older partial database refuses and rollback past the pruned checkpoint refuses before writes. Compare data in each path as well as schema.

## M07 · Competing writers and boot readiness

Run on all three backends. Use a fresh lab, apply the initial file, seed with `qa_seed_many`, and apply expand. Use two terminals from the same lab directory and database.

1. Run `qa apply project:0003_backfill` in terminal A. While `qa_items` has between 3 and 79 scores filled, run the same command in B. Capture timestamps, stdout, stderr and the project ledger. The second process waits or reports no work after the first succeeds. Exactly 80 backfill batches commit and `qa_wrong_scores` returns `0`.
2. Repeat on a fresh lab, holding an application write transaction against a row or table the migration needs. For example, in a native client open a transaction and update a known `qa_items` row without committing. On SQLite use `BEGIN IMMEDIATE` to reserve the writer. Start the migration and release the blocker within the configured lock timeout. Record the wait and confirm writes and migrations complete in the expected order. Repeat past the configured timeout and record the refusal or retry before removing the blocker and rerunning.
3. For boot recovery, reset the lab again with 80 items and expand applied. Start `"$QA_BIN" runserver --bind 127.0.0.1:9081` and record its PID and output. During the backfill start a second replica on port 9082. On both replicas capture `curl -sS -o /dev/null -w '%{http_code}\n' http://127.0.0.1:9081/ready` using the matching port, and also query `/health`. As soon as both processes are live and both readiness probes return 503, kill only the holder with KILL. Expect the second replica to resume, open readiness with 200, and leave each backfill batch applied once. Check final schema and rows through the independent SQL client. Terminate the surviving lab replica when finished.

Pass when run ownership serializes conflicting migration writes and no process serves as ready during incomplete migration. If testing a run longer than 30 seconds, capture changing heartbeat values. For SQLite the active run may refresh the heartbeat sidecar `<db file>-rgo-beat` while a unit holds the writer. Check the database and sidecar from the lab directory.

## M08 · Tenant rollout, isolation and recovery

Run on PostgreSQL in schema and database modes, and on MySQL and SQLite in database mode. This procedure uses the fixture's real tenancy CLI. For PostgreSQL schema mode, provision the documented migrator permissions and revoke `TEMPORARY` from `PUBLIC` on the disposable registry database before provisioning tenant roles. Validate tenant HTTP behavior separately with the candidate application and a route that opens the tenant database. [Tenancy migration permissions](migrations-v2.md#rights)

1. In a fresh lab move `0002_expand.json`, `0003_backfill.json` and `0004_contract.json` outside `migrations`. Export `MIGRATION_V2_LAB_TENANCY=1`, `RUSTANGO_APEX_DOMAIN=localhost` and a disposable `RUSTANGO_SECRET_KEY` (for example with `openssl rand -base64 48`). Run `qa apply` to initialize the registry. Create `alpha`, `beta` and `gamma` with `"$QA_BIN" create-tenant alpha --mode schema --schema-name qa_alpha` on PostgreSQL schema mode, or `"$QA_BIN" create-tenant alpha --mode database --database-url "$QA_ALPHA_URL"` in database mode. Repeat with distinct schemas or disposable URLs for the other two tenants. Keep `DATABASE_URL` on the registry when using these commands. On SQLite use a different file per tenant, such as `QA_ALPHA_URL="sqlite://$QA_WORK/alpha.sqlite3?mode=rwc"`.
2. Seed one item at ID 1 in each tenant using its native SQL client. Give each item a distinct `label`, `amount` and `legacy_code`. Use schema-qualified tables or set the tenant's search path in PostgreSQL schema mode. Run `"$QA_BIN" drop-tenant gamma --confirm gamma` to make it inactive while retaining its data. Place `0002_expand.json` back in `migrations` and run `qa apply --phase expand --active-only`. Native catalogs should show the new score column only on alpha and beta. Run plain `qa apply` and verify gamma also has that column and the registry scope has no `qa_items`.
3. Install a test trigger on beta's `qa_items` that rejects updates to scores. On PostgreSQL use a `BEFORE UPDATE OF score` row trigger that calls a PL/pgSQL function with `RAISE EXCEPTION 'qa forced failure'`. On MySQL use a `BEFORE UPDATE` row trigger with `SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'qa forced failure'`. On SQLite use `CREATE TRIGGER qa_fail BEFORE UPDATE OF score ON qa_items BEGIN SELECT RAISE(ABORT, 'qa forced failure'); END;`. Place both remaining files in `migrations`.
4. Capture `qa status`, the fleet/cache queries below and each tenant's native schema and rows. Run `qa apply --canary unknown --parallel 2`. It must refuse before a database write. Then run `qa apply --canary alpha --parallel 2`. It must report beta's failure and leave contract pending, including on alpha. Query alpha and gamma for correct isolated scores and verify beta's failed data did not affect either other tenant.
5. Remove the test trigger, rerun the same apply and verify all three tenant schemas reach the contract head, with their original independent labels and correct scores. The inactive gamma is included by default. Then run `qa down 1 --tenant alpha --plan` and `qa down 1 --tenant alpha`. Only alpha should return to the expand schema, with its own archived value restored. Reapply and run `qa check --drift` and `qa status`. Capture the registry cache and the actual tenant ledgers.
6. With the candidate application running, use a tenant route that queries its own database. During a staged beta failure, requests for beta should return 503 maintenance after the server observes the cache change (poll for at least 5 seconds). Alpha should keep serving and return only alpha's marker. Verify beta returns its original marker and normal status after recovery. Repeat the fail-fast or canary policy used in deployment with beta as the first canary and verify later tenants did no migration work.

```sql
SELECT run_id,direction,state,heartbeat_at,started_at,finished_at,detail
FROM __rustango_fleet_runs__ ORDER BY started_at,run_id;
SELECT slug,state,head,error_class,run_id,updated_at
FROM __rustango_tenant_migrations__ ORDER BY slug;
```

For registry-first ordering, repeat with a candidate migration on each target. For fleet rollback, induce a blocker in one tenant, use `qa down 1 --all-tenants --registry --plan`, and verify refusal preserves all heads. During a separate interrupted rollback capture the saved targets, then repeat the same command and verify tenants that already reached those targets do not roll back another file.

The lab passed the fleet checks through step 5 on PostgreSQL in schema and database modes, and on MySQL and SQLite in database mode. The candidate-app HTTP check in step 6 needs a separate run.

## M09 · Release rehearsal at representative size

Use the actual application builds and migration files on a recent anonymized copy, or synthetic data with comparable size, skew, null rates, key sparsity and index distribution. Repeat on each deployed database topology. Record the deployment's lock, request latency, replica lag, runtime, extra disk and restore-time limits before the run so the operator can compare measurements.

1. Take a consistent native backup and restore it to a second disposable database before starting the rehearsal. For SQLite use `.backup`, for PostgreSQL use `pg_dump --format=custom` and `pg_restore`, and for MySQL use `mysqldump --single-transaction` while the source has no concurrent DDL, then reload into a new database. Capture counts, schema definitions and key-ordered exports of affected fields for both copies. Use the application's documented backup procedure for a multi-database or replicated deployment.
2. Run the release's online `dbmigrate check`, `apply --plan` and `check --drift` against the source copy. While driving representative application traffic, apply expand and backfill. Record phase duration, query latency/errors, lock waits, backend replication lag where applicable, peak storage, and migration progress. Exercise the documented pause or deploy interruption and resume. Gate contract on application compatibility and completed backfill.
3. Rehearse the actual rollback or restore decision at the planned cutover point. Where a change is reversible, prove that rows and schema after `down` match the intended previous release. Where restoration is required, restore again from the pre-migration backup and boot the previous release against it. Capture recovery duration and the oldest/newest write visible at the agreed recovery point.
4. Complete a clean expand-to-contract rollout on a fresh copy, then run application reads, writes, integrity checks and `check --drift`. Compare normalized final schema and data invariants with the interrupted-and-resumed run. Pass when the final state and recovery evidence agree with the release plan and all agreed limits.

Record a pass or failure per scenario, backend and topology. Include a link to the CLI and native catalog evidence for each result. Keep successful and failed attempts so release reviewers can distinguish an expected refusal from a migration that corrupted state.
