#!/usr/bin/env bash
# Prints the licenses that go with the static binary: reel's own, and the notices of everything
# linked into it, which are PyYAML's part of src/yaml.rs, the crates, the typeface, Rust's standard library and
# musl. Takes the target triple the binary was built for. Fails when a crate brings no license.
set -euo pipefail
cd "$(dirname "$0")/.."

target=$1

section() {
    printf '\n%s\n%s\n%s\n\n' "${line:=$(printf '=%.0s' {1..80})}" "$1" "$line"
}

echo "reel is free software under the GNU Lesser General Public License, version 2.1 or later."
echo "Parts of it are derived from FFmpeg and PyYAML, and it contains the crates and libraries below."

section "reel, and FFmpeg 6.1.1, from which parts of it are derived"
cat LICENSE

section "FFmpeg's copyright notices"
grep -rhoE '^// +Copyright .*' src --include='*.rs' --exclude=yaml.rs | sed -E 's|^// +||' | sort -u

section "PyYAML, from which the YAML writer is derived"
sed -n '/^\/\/ Copyright/,/^$/s|^// \{0,1\}||p' src/yaml.rs

registry=${CARGO_HOME:-$HOME/.cargo}/registry/src
crates=$(cargo tree --locked -e normal,no-proc-macro --target "$target" --prefix none --format '{p}|{l}' |
    sed 's/ (\*)$//' | sort -u | grep -v '^reel ')
while IFS='|' read -r crate license; do
    name=${crate%% *}
    version=${crate#* v}
    # Of a dual license the MIT text is enough, so the Apache one stays out.
    files=$(find "$registry"/*/"$name-$version" -maxdepth 1 -type f \
        \( -iname 'licen[sc]e*' -o -iname '*-license' \) ! -iname '*apache*' | sort)
    if [ -z "$files" ]; then
        echo "licenses.sh: no license file in crate $name $version ($license)" >&2
        exit 1
    fi
    section "$name $version ($license)"
    while read -r file; do cat "$file"; done <<<"$files"
done <<<"$crates"

section "Saira Semi Condensed, the typeface of reel browser"
cat src/browser/font/OFL.txt

section "musl"
cat scripts/licenses/musl.txt

section "The Rust standard library"
sed -e 's/<[^>]*>//g' -e 's/&#34;/"/g' -e "s/&#39;/'/g" -e 's/&#60;/</g' -e 's/&#62;/>/g' \
    "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" | cat -s
