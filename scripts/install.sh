#!/usr/bin/env bash
# Installs reel, the latest release or the one named:
#
#   curl -fsSL https://github.com/elnebuloso/reel/releases/latest/download/install.sh | bash
#   curl -fsSL https://github.com/elnebuloso/reel/releases/latest/download/install.sh | bash -s -- v0.1.0
#
# REEL_INSTALL_DIR is where reel goes (default /usr/local/bin); sudo is asked for only where that
# folder is not writable. REEL_RELEASES points at other releases, for the tests.
set -euo pipefail

fail() {
    echo "install.sh: $1" >&2
    exit "${2:-1}"
}

# Called in the last line, so a script cut off while downloading runs nothing.
main() {
    local version=${1:-latest}
    local releases=${REEL_RELEASES:-https://github.com/elnebuloso/reel/releases}
    local dir=${REEL_INSTALL_DIR:-/usr/local/bin}
    local name=reel-x86_64-linux url file sudo=

    [ "$(uname -s) $(uname -m)" = "Linux x86_64" ] ||
        fail "reel is built for Linux on x86_64 only, not $(uname -s) $(uname -m)"
    if [ "$version" = latest ]; then
        url=$releases/latest/download
    elif [[ $version =~ ^v?[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
        url=$releases/download/v${version#v}
    else
        fail "the version looks like v1.2.3 or latest, not $version" 2
    fi

    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    for file in "$name" "$name.sha256"; do
        curl -fsSL --output "$work/$file" "$url/$file" ||
            fail "could not download $url/$file, is the version right?"
    done
    (cd "$work" && sha256sum --check --quiet "$name.sha256") ||
        fail "the download does not match its checksum, nothing was installed"
    chmod 755 "$work/$name"

    if ! mkdir -p "$dir" 2>/dev/null || [ ! -w "$dir" ]; then
        sudo=sudo
        sudo mkdir -p "$dir"
    fi
    # Copied in beside it and renamed over it: a reel running from cron keeps its old file.
    $sudo cp "$work/$name" "$dir/.reel.new"
    $sudo mv -f "$dir/.reel.new" "$dir/reel"
    echo "installed $("$dir/reel" --version) as $dir/reel"
}

main "$@"
