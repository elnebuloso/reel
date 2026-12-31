#!/usr/bin/env bash
# Runs scripts/install.sh against releases laid out in a scratch folder and read through file://
# URLs, with a stand-in for the binary that only reports its version.
set -euo pipefail
cd "$(dirname "$0")/.."

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
name=reel-x86_64-linux

release() {
    mkdir -p "$scratch/releases/$1"
    printf '#!/bin/sh\necho "reel %s"\n' "$2" >"$scratch/releases/$1/$name"
    (cd "$scratch/releases/$1" && sha256sum "$name" >"$name.sha256")
}
release latest/download 1.3.0
release download/v1.2.3 1.2.3
release download/v9.9.9 9.9.9
echo "tampered" >>"$scratch/releases/download/v9.9.9/$name"

# The system is pinned, so the tests give the same result everywhere.
system() {
    mkdir -p "$scratch/$1"
    printf '#!/bin/sh\n[ "$1" = -s ] && echo %s || echo %s\n' "$2" "$3" >"$scratch/$1/uname"
    chmod 755 "$scratch/$1/uname"
}
system linux Linux x86_64
system mac Darwin arm64

failed=0
# Runs install.sh on a system with the arguments given; expects the exit code and a line of its output.
expect() {
    local code=$1 line=$2 on=$3
    shift 3
    local out status=0
    out=$(PATH="$scratch/$on:$PATH" REEL_RELEASES="file://$scratch/releases" \
        REEL_INSTALL_DIR="$scratch/bin" bash scripts/install.sh "$@" 2>&1) || status=$?
    if [ "$status" != "$code" ] || ! grep -qF -- "$line" <<<"$out"; then
        echo "FAILED: install.sh $* gave $status, expected $code and '$line':"
        echo "$out"
        failed=1
    fi
}

expect 0 "installed reel 1.3.0 as $scratch/bin/reel" linux
expect 0 "installed reel 1.3.0" linux latest
expect 0 "installed reel 1.2.3" linux 1.2.3
expect 0 "installed reel 1.2.3 as $scratch/bin/reel" linux v1.2.3
expect 1 "is the version right?" linux v2.0.0
expect 1 "does not match its checksum" linux v9.9.9
expect 2 "looks like v1.2.3 or latest, not banana" linux banana
expect 1 "for Linux on x86_64 only, not Darwin arm64" mac
[ "$("$scratch/bin/reel")" = "reel 1.2.3" ] || { echo "FAILED: a rejected download replaced reel"; failed=1; }

[ "$failed" = 0 ] && echo "install.sh: all cases passed"
exit "$failed"
