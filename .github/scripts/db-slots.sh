#!/usr/bin/env bash
# Start one database server per nextest slot, on ports 5432, 5433, … or 3306, 3307, …
# Usage: db-slots.sh postgres|mysql|mariadb <slots>. `db-slot-runner.sh` sends each test to its server.
set -euo pipefail
kind=$1 slots=$2
ghcr=ghcr.io/ujeenet

# No server here waits for the disk: a test database need not survive a crash.
start() {
  local i=$1
  case $kind in
    postgres)
      docker network create "slot$i" >/dev/null
      docker run -d --name "db$i" --network "slot$i" -p "$((5432 + i)):5432" \
        -e POSTGRES_USER=rustango -e POSTGRES_PASSWORD=rustango -e POSTGRES_DB=rustango_test \
        "$ghcr/ci-pgvector:pg16" \
        postgres -c fsync=off -c full_page_writes=off -c synchronous_commit=off >/dev/null
      docker run -d --name "pgbouncer$i" --network "slot$i" -p "$((6432 + i)):6432" \
        -e DB_HOST="db$i" -e DB_USER=rustango -e DB_PASSWORD=rustango \
        -e POOL_MODE=transaction -e AUTH_TYPE=scram-sha-256 \
        -e MAX_PREPARED_STATEMENTS=100 -e LISTEN_PORT=6432 \
        "$ghcr/ci-pgbouncer:v1.26.1-p0" >/dev/null
      ;;
    mysql | mariadb)
      local image="$ghcr/ci-mysql:8.0"
      [ "$kind" = mariadb ] && image="$ghcr/ci-mariadb:11.4"
      docker run -d --name "db$i" -p "$((3306 + i)):3306" \
        -e MYSQL_ROOT_PASSWORD=rustango -e MYSQL_DATABASE=rustango_test \
        -e MYSQL_USER=rustango -e MYSQL_PASSWORD=rustango \
        "$image" --innodb-flush-log-at-trx-commit=0 --sync-binlog=0 >/dev/null
      ;;
    *) echo "unknown database: $kind" >&2; exit 2 ;;
  esac
}

# Over TCP: the server of the image's first setup listens on its socket only.
answers() {
  case $kind in
    postgres) docker exec "db$1" pg_isready -q -h 127.0.0.1 -U rustango -d rustango_test ;;
    # The suites make databases, logins and roles, and read `performance_schema`.
    mysql | mariadb)
      local client=mysql
      [ "$kind" = mariadb ] && client=mariadb
      docker exec "db$1" "$client" -h 127.0.0.1 -uroot -prustango -e \
        "GRANT ALL PRIVILEGES ON *.* TO 'rustango'@'%' WITH GRANT OPTION" 2>/dev/null
      ;;
  esac
}

for ((i = 0; i < slots; i++)); do start "$i"; done
for ((i = 0; i < slots; i++)); do
  for ((try = 0; ; try++)); do
    answers "$i" && break
    if ((try == 90)); then docker logs "db$i"; exit 1; fi
    sleep 1
  done
done
echo "$slots $kind servers are up"
