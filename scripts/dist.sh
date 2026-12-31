#!/usr/bin/env bash
# Builds the binary a release ships: dist/reel-x86_64-linux, linked statically against musl so it
# runs on any amd64 Linux whatever its glibc, with dist/reel-x86_64-linux.sha256, the licenses of all
# it contains, dist/reel-x86_64-linux.licenses.txt, and install.sh beside it.
# VERSION (like v1.2.3) is the version the binary reports in `--version` and in the sidecars it
# writes; without it the binary keeps the version in Cargo.toml. Cargo.toml and Cargo.lock are
# put back as they were when the build ends.
set -euo pipefail
cd "$(dirname "$0")/.."

target=x86_64-unknown-linux-musl
name=reel-x86_64-linux
version=${VERSION:-}
version=${version#v}

if [ -n "$version" ]; then
    if ! [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
        echo "VERSION must look like v1.2.3, not ${VERSION}" >&2
        exit 2
    fi
    cp Cargo.toml Cargo.toml.orig
    cp Cargo.lock Cargo.lock.orig
    trap 'mv Cargo.toml.orig Cargo.toml; mv Cargo.lock.orig Cargo.lock' EXIT
    sed -i "0,/^version = .*/s//version = \"$version\"/" Cargo.toml
    # The version line right after reel's own entry in the lock file.
    awk -v v="$version" 'own && /^version = / { $0 = "version = \"" v "\""; own = 0 }
        { own = own || $0 == "name = \"reel\""; print }' Cargo.lock.orig >Cargo.lock
fi

cargo build --release --locked --target "$target"

mkdir -p dist
cp "target/$target/release/reel" "dist/$name"
(cd dist && sha256sum "$name" >"$name.sha256")
scripts/licenses.sh "$target" >"dist/$name.licenses.txt"
cp scripts/install.sh dist/

reported=$("dist/$name" --version)
echo "built dist/$name: $reported"
if [ -n "$version" ] && [ "$reported" != "reel $version" ]; then
    echo "the binary reports '$reported', not 'reel $version'" >&2
    exit 1
fi
