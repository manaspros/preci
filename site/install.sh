#!/bin/sh
# Installs preci on Linux, macOS and Git Bash on Windows.
#
#   curl -fsSL https://preci.manaschoudhary.dev/install.sh | sh
#
# This file only fetches the installer of the newest release, which checks what it downloads, and
# runs it. To read that one first, open the address below.
set -eu

main() {
    url=https://github.com/manaspros/preci/releases/latest/download/install.sh
    if ! script=$(curl -fsSL "$url"); then
        echo "preci install: the installer could not be downloaded from $url. Nothing was changed." >&2
        echo "Next: check your connection, then run the same command again" >&2
        exit 1
    fi
    sh -c "$script"
}

# Called last, so a half-downloaded script runs nothing.
main
