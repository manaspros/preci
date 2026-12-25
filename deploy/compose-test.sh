#!/usr/bin/env bash
# Builds and starts deploy/docker-compose.yml and checks it. DATABASE is sqlite or postgres.
# For before-release.yml, on Linux: it needs Docker.
set -eo pipefail
export COMPOSE_FILE=deploy/docker-compose.yml COMPOSE_PROFILES=""
if [ "$DATABASE" = postgres ]; then export COMPOSE_PROFILES=postgres; fi
# Waits up to two minutes for the server to answer.
HEALTHY="curl -fsS --retry 60 --retry-delay 2 --retry-all-errors --retry-max-time 120 http://localhost:8787/healthz"
stop() {
  status=$?
  if [ "$status" != 0 ]; then docker compose logs; fi
  docker compose down --volumes
}
trap stop EXIT

echo "== Build and start"
docker compose up --detach --build

echo "== Wait for /healthz"
$HEALTHY

echo "== The log has the setup link"
log=$(docker compose logs server)
grep -E 'Open http://localhost:8787/setup\?token=[^ ]+ to finish setup' <<<"$log"

echo "== The server isn't root and can't change its own files"
# The server itself is process 1, so `docker stop` reaches it.
test "$(docker compose exec -T server cat /proc/1/comm)" = preci-server
test "$(docker compose exec -T server stat -c %u /proc/1)" != 0
test "$(docker compose exec -T server id -u)" != 0
test "$(docker inspect -f '{{.HostConfig.ReadonlyRootfs}}' "$(docker compose ps -q server)")" = true

echo "== Only this machine can reach the server"
test "$(docker compose port server 8787)" = 127.0.0.1:8787

echo "== It uses SQLite in the volume"
if [ "$DATABASE" = sqlite ]; then
  docker compose exec -T server test -f /data/preci.db
  test -z "$(docker compose ps -q postgres 2>/dev/null)"
fi

echo "== It uses Postgres, on an internal network"
if [ "$DATABASE" = postgres ]; then
  docker compose exec -T server test ! -e /data/preci.db
  rows=$(docker compose exec -T postgres psql -U preci -d preci -tAc 'SELECT count(*) FROM settings')
  test "$rows" -ge 1
  test "$(docker network inspect -f '{{.Internal}}' preci_database)" = true
  test "$(docker inspect -f '{{len .NetworkSettings.Networks}}' "$(docker compose ps -q postgres)")" = 1
  test "$(docker inspect -f '{{json .HostConfig.PortBindings}}' "$(docker compose ps -q postgres)")" = '{}'
fi

echo "== Restarting and recreating keep the data"
sql() {
  if [ "$DATABASE" = postgres ]; then
    docker compose exec -T postgres psql -U preci -d preci -v ON_ERROR_STOP=1 -tAc "$1"
  else
    docker run --rm --user 10001:10001 -v preci_data:/data python:3-slim python -c \
      'import sqlite3, sys
db = sqlite3.connect("/data/preci.db")
for row in db.execute(sys.argv[1]): print(row[0])
db.commit()' "$1"
  fi
}
kept() { test "$(sql "SELECT value FROM settings WHERE key = 'ci_marker'")" = kept; }
sql "INSERT INTO settings (key, value) VALUES ('ci_marker', 'kept')"

docker compose restart
$HEALTHY
kept

docker compose stop server
test "$(docker inspect -f '{{.State.ExitCode}}' "$(docker compose ps -aq server)")" = 0

# A new container has only what's in the volumes.
docker compose down
docker compose up --detach
$HEALTHY
kept

echo "== No secret is in the image"
image=$(docker compose images -q server)
history=$(docker history --no-trunc --format '{{.CreatedBy}}' "$image")
settings=$(docker image inspect -f '{{json .Config}}' "$image")
if grep -iE 'password|secret|token|private key|database_url' <<<"$history$settings"; then
  echo "The image's history or settings name a secret." >&2
  exit 1
fi
test -z "$(docker run --rm --entrypoint ls "$image" -A /data)"
if [ "$DATABASE" = postgres ]; then
  password=$(docker compose exec -T server cat /secrets/password)
  test "${#password}" = 64
  seen="$history$settings$(docker compose config)$(docker compose logs)$(docker inspect "$(docker compose ps -q server)")"
  if grep -qF "$password" <<<"$seen"; then
    echo "The database password shows up outside the volume." >&2
    exit 1
  fi
fi
