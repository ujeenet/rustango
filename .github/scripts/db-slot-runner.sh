#!/usr/bin/env bash
# Cargo target runner: gives a test the database server of its nextest slot, so
# tests side by side never share one. The servers come from `db-slots.sh`.
slot=${NEXTEST_TEST_GLOBAL_SLOT:-0}
if ((slot > 0)); then
  [ -n "${DATABASE_URL:-}" ] && export DATABASE_URL=${DATABASE_URL/:5432\//:$((5432 + slot))/}
  [ -n "${PGBOUNCER_TEST_URL:-}" ] && export PGBOUNCER_TEST_URL=${PGBOUNCER_TEST_URL/:6432\//:$((6432 + slot))/}
  [ -n "${MYSQL_TEST_URL:-}" ] && export MYSQL_TEST_URL=${MYSQL_TEST_URL/:3306\//:$((3306 + slot))/}
  [ -n "${MARIADB_TEST_URL:-}" ] && export MARIADB_TEST_URL=${MARIADB_TEST_URL/:3306\//:$((3306 + slot))/}
fi
exec "$@"
