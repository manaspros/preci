#!/bin/sh
# Installs preci on Linux, macOS and Git Bash on Windows.
#
#   curl -fsSL https://preci.manaschoudhary.dev/install.sh | sh
#
# This file only fetches the installer of the newest release, which checks what it downloads, and
# runs it. To read that one first, open the address below.
set -eu

failed() {
    echo "preci install: the installer could not be downloaded from $url. Nothing was changed." >&2
    echo "Next: check your connection and that there is a release at https://github.com/manaspros/preci/releases, then run the same command again" >&2
    exit 1
}

main() {
    url=https://github.com/manaspros/preci/releases/latest/download/install.sh
    # Alpine and some other small systems have wget and no curl.
    if command -v curl >/dev/null 2>&1; then
        script=$(curl -fsSL "$url") || failed
    else
        script=$(wget -qO- "$url") || failed
    fi
    sh -c "$script"
}

# Called last, so a half-downloaded script runs nothing.
main
