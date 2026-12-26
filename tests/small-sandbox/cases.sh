#!/usr/bin/env bash
# What preci says in the odd places where agents work: no cgroup file, a limit on processes, a tiny
# /dev/shm, a HOME that can't be written, no git identity. All as root. Needs Linux with Docker.
# usage: PRECI=<static preci> cases.sh
set -uo pipefail

preci=$(cd "$(dirname "$PRECI")" && pwd)/$(basename "$PRECI")
image=node:24-bookworm
docker pull -q "$image"

make='mkdir /tmp/r && cd /tmp/r && git init -q -b main && cat > .preci.yml <<YML
version: 1
checks:
  ok: { run: "echo fine", shell: true }
  bad: { run: "echo \"a.c:1: error: wrong\"; exit 1", shell: true }
  many: { run: "for i in \$(seq 60); do sleep 2 & done; wait", shell: true }
YML
git add .preci.yml && git -c user.name=a -c user.email=a@invalid commit -qm checks'

# case <name> <script before preci> <docker options...>
case_() {
  local name=$1 before=$2
  shift 2
  echo "=================== $name"
  docker run --rm --network none "$@" -v "$preci:/usr/local/bin/preci:ro" "$image" bash -c "$make
$before
timeout 120 preci run; echo \"== preci run ended with \$?\"
timeout 60 preci -- sh -c 'echo through'; echo \"== preci -- ended with \$?\"" 2>&1
}

case_ plain ':'
case_ no-cgroup-files ':' -m 1g --tmpfs /sys/fs/cgroup
case_ pids-limit-64 ':' --pids-limit 64
case_ pids-limit-24 ':' --pids-limit 24
case_ pids-limit-12 ':' --pids-limit 12
case_ shm-1m ':' --shm-size 1m
case_ home-read-only 'export HOME=/sys' -m 1g
case_ root-read-only ':' --read-only --tmpfs /tmp:exec
case_ another-owner 'chown -R 1000:1000 /tmp/r'
case_ 256-mb ':' -m 256m --memory-swap 256m
