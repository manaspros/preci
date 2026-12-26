#!/bin/sh
# Run the tests of some crates, with cargo-nextest when this computer has it: it runs the test
# programs at the same time, plain cargo runs them one after the other.
#   sh tests/run.sh [--lib|--tests] <crate>...
#   sh tests/run.sh --test <file>... <crate>      only these test files of the crate
# Under nextest the whole workspace is built and the crates are picked with a filter, so that every
# check shares one build. `--tests` is the test files of a crate.
set -e
what=
case $1 in --lib | --tests) what=$1; shift ;; esac
files=
while [ "$1" = --test ]; do files="$files $2"; shift 2; done
# The exit tests are ignored in a plain `cargo test`. They are asked for here.
exit_tests=
if [ "$*" = preci-e2e ]; then exit_tests=1; fi
if cargo nextest --version >/dev/null 2>&1; then
  filter=
  for crate; do filter="$filter${filter:+ | }package($crate)"; done
  case $what in
    --lib) filter="($filter) & kind(lib)" ;;
    --tests) filter="($filter) & kind(test)" ;;
  esac
  if [ -n "$files" ]; then
    names=
    for file in $files; do names="$names${names:+ | }binary(=$file)"; done
    filter="($filter) & ($names)"
  fi
  # PRECI_JOBS: a check that takes preci's worker limits out of the environment passes them here.
  exec cargo nextest run --workspace --locked --no-fail-fast -E "$filter" \
    ${exit_tests:+--run-ignored all} ${PRECI_JOBS:+--test-threads "$PRECI_JOBS"}
fi
packages=
for crate; do packages="$packages -p $crate"; done
for file in $files; do what="$what --test $file"; done
exec cargo test --locked --no-fail-fast $packages $what ${exit_tests:+-- --include-ignored}
