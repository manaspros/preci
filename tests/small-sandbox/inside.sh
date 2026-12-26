#!/usr/bin/env bash
# Runs in the measured container: the three checks of `measure.sh`, started together.
repo=$1 mode=$2
cd /repo || exit 2
started=$(date +%s)
if [ "$mode" = preci ]; then
  timeout 600 preci run --json >/out/preci.json 2>/out/preci.err
  echo $? >/out/preci.code
  # The logs of the checks, for whoever asks why.
  find .git -name '*.log' -path '*preci*' -exec cp {} /out/ \;
else
  while read -r name command; do
    { timeout 600 bash -c "$command" >"/out/$name.log" 2>&1; echo $? >"/out/$name.code"; } &
  done <"/measure/$repo.checks"
  wait
fi
echo $(($(date +%s) - started)) >/out/seconds
cat /sys/fs/cgroup/memory.peak >/out/peak
cat /sys/fs/cgroup/memory.events >/out/memory.events
