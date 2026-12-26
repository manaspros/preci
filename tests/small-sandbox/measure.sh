#!/usr/bin/env bash
# What three checks of a real repo do in a container with little memory, without and with preci.
# Needs Linux with Docker, cgroup v2, jq and sudo, such as a hosted runner of GitHub.
# usage: PRECI=<static preci> measure.sh <vue|bat> <GB> <round> <out folder>
set -euo pipefail

repo=$1 gb=$2 round=$3 out=$(mkdir -p "$4" && cd "$4" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
preci=$(cd "$(dirname "$PRECI")" && pwd)/$(basename "$PRECI")
work=$(mktemp -d)
mkdir "$work/repo" "$work/cache"

case $repo in
vue)
  url=https://github.com/vuejs/core commit=2f58b13776679d67f1de87f45e148d72ea73ef9e image=node:24-bookworm
  setup='corepack enable && pnpm install --frozen-lockfile'
  ;;
bat)
  url=https://github.com/sharkdp/bat commit=25f4f96ea3afb6fe44552f3b38ed8b1540ffa1b3 image=rust:1-bookworm
  setup='rustup component add clippy && cargo fetch --locked && rustup show && cp -a "$RUSTUP_HOME" /cache/rustup'
  ;;
*) echo "measure.sh: no repo \`$repo\`" >&2; exit 2 ;;
esac

git -C "$work/repo" init -q -b measured
git -C "$work/repo" fetch -q --depth 1 "$url" "$commit"
git -C "$work/repo" reset -q --hard FETCH_HEAD
cp "$here/$repo.preci.yml" "$work/repo/.preci.yml"
git -C "$work/repo" add .preci.yml
git -C "$work/repo" -c user.name=measure -c user.email=measure@invalid commit -qm checks

env=(-e CI=true -e PUPPETEER_SKIP_DOWNLOAD=1)
case $repo in
vue) env+=(-e COREPACK_HOME=/cache/corepack -e npm_config_store_dir=/cache/pnpm -e COREPACK_ENABLE_DOWNLOAD_PROMPT=0) ;;
bat) env+=(-e CARGO_HOME=/cache/cargo) ;;
esac
# All of this is outside the limit.
docker run --rm "${env[@]}" -v "$work/repo:/repo" -v "$work/cache:/cache" -w /repo "$image" bash -ec "$setup"
case $repo in
vue) after='corepack enable' ;;
bat) after=':' env+=(-e RUSTUP_HOME=/cache/rustup) ;;
esac

# one <mode> <limit in GB, or 0>
one() {
  local mode=$1 limit=$2 name="$repo-${2}g-r$round-$1" memory=()
  [ "$limit" = 0 ] || memory=(-m "${limit}g" --memory-swap "${limit}g")
  # A new copy for each run. Nothing is deleted: the runner is thrown away.
  local run
  run=$(mktemp -d)
  sudo cp -a "$work/repo/." "$run"
  sudo chown -R 0:0 "$run"
  mkdir -p "$out/$name"
  echo "::group::$name"
  # No network: an agent's sandbox mostly has none, and nothing of the checks needs it.
  docker run --rm --network none --cpus 2 "${memory[@]}" "${env[@]}" \
    -v "$run:/repo" -v "$work/cache:/cache" -v "$out/$name:/out" \
    -v "$preci:/usr/local/bin/preci:ro" -v "$here:/measure:ro" -w /repo \
    "$image" bash -c "$after; exec bash /measure/inside.sh $repo $mode" || echo "container ended with $?" | tee "$out/$name/container"
  sudo chmod -R a+rwX "$out/$name"
  summary "$name" "$mode" "$limit"
  echo "::endgroup::"
}

summary() {
  local dir="$out/$1" mode=$2 limit=$3
  read_or() { cat "$dir/$1" 2>/dev/null || echo "$2"; }
  local oom peak seconds checks
  oom=$(awk '$1 == "oom_kill" { print $2 }' "$dir/memory.events" 2>/dev/null || echo '?')
  peak=$(( $(read_or peak 0) >> 20 ))
  seconds=$(read_or seconds '?')
  if [ "$mode" = preci ]; then
    checks=$(jq -r '[.checks[] | "\(.name)=\(.status)/\(.exit_code // "-")\(if .resources.shortage then "/short" else "" end)\(if .resources.retried then "/retried" else "" end)/\((.resources.peak_bytes // 0) / 1048576 | floor)MB"] | join(" ")' "$dir/preci.json" 2>/dev/null || echo 'no report')
    checks="exit=$(read_or preci.code '?') $checks"
    cat "$dir/preci.err" || true
    jq . "$dir/preci.json" || cat "$dir/preci.json" || true
  else
    checks=$(cd "$dir" && for f in *.code; do printf '%s=%s ' "${f%.code}" "$(cat "$f")"; done)
  fi
  if [ "${oom:-0}" != 0 ] || [[ $checks != *"=0"* && $mode != preci ]]; then tail -n 25 "$dir"/*.log 2>/dev/null || true; fi
  printf 'RESULT\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$repo" "$limit" "$round" "$mode" "$seconds" "$peak" "$oom" "$checks" | tee -a "$out/results.tsv"
}

# Without a limit, to know that the checks are green at all.
[ "$round" != 1 ] || one plain 0
one plain "$gb"
one preci "$gb"
