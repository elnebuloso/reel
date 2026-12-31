#!/usr/bin/env bash
# Times reel against ffmpeg, each check against the ffmpeg call that looks equally deep, and counts
# what both report on films damaged on purpose (scripts/bench-damage.py). Writes the result as a
# report to docs/bench/<date>.md and prints it. Needs ffmpeg with libx265, python3, curl, unzip and xz.
#
# Besides the installed ffmpeg it measures newer ones, static builds downloaded once into
# .tmp/ffmpeg/ and never installed.
#
# The film is Big Buck Bunny, (c) 2008 Blender Foundation, www.bigbuckbunny.org, CC BY 3.0. It is
# downloaded once into .tmp/bbb/ and repeated there to files of about 1 GB, 3 GB in all.
#
# RUNS (default 5) and FULL_RUNS (default 3) set the number of runs; each step reports the median.
# CASES (default 25) sets how many films each kind of damage gets per format. The run starts once
# the load is below CALM (default 0.5). DISK (default .) is a folder on the disk that has to keep
# 10 GB free: under WSL the Windows drive with the virtual disk, whose own free space says nothing.
set -euo pipefail
cd "$(dirname "$0")/.."

runs=${RUNS:-5}
full_runs=${FULL_RUNS:-3}
cases=${CASES:-25}
calm=${CALM:-0.5}
disk=${DISK:-.}
url=https://download.blender.org/peach/bigbuckbunny_movies/big_buck_bunny_720p_h264.mov.zip
sum=b0c9ade80b086179feee41514929de583966eec87c703575d97f051f88b33b67
films=.tmp/bbb
source=$films/big_buck_bunny_720p_h264.mov
work=.tmp/bench
reel=target/release/reel
# The last build of a month stays online for two years, a daily one for 14 days.
builds=https://github.com/BtbN/FFmpeg-Builds/releases/download
newer=(
    "autobuild-2026-07-31-14-10/ffmpeg-n7.1.5-12-g1fdbca85aa-linux64-gpl-7.1.tar.xz c1e6caf48923dd8e6bc5e54d51ba70c321175b8162ae9c414c392990e72f0e79"
    "autobuild-2026-10-31-12-59/ffmpeg-n8.1.3-27-g8dca1586f4-linux64-gpl-8.1.tar.xz 41e9c565594c390622cf968d82fa4135d9e9a11d06c1515644288cbc844e3380"
    "autobuild-2026-11-30-12-45/ffmpeg-n9.1-7-gb19b76de55-linux64-gpl-9.1.tar.xz 1baa4ab43583a6c9882e7c7e61ed3bf16f8f09254c9a4265d616c30fe1fdf173"
)

free_gb() {
    df -BG --output=avail "$disk" | tail -1 | tr -dc 0-9
}

mkdir -p "$films"
if [ ! -e "$films/ready" ]; then
    if [ "$(free_gb)" -lt 15 ]; then
        echo "only $(free_gb) GB free, the films need 4 GB and 10 GB are to stay free"
        exit 1
    fi
    if [ ! -e "$source" ]; then
        curl -fsSL -o "$films/film.zip" "$url"
        echo "$sum  $films/film.zip" | sha256sum -c -
        unzip -oq "$films/film.zip" -d "$films"
        rm "$films/film.zip"
    fi
    # the timecode track of the source is no part of the comparison, ffmpeg cannot copy it
    make_film() { ffmpeg -v error -nostdin -y "$@"; }
    make_film -i "$source" -map 0:v -map 0:a -c copy -write_tmcd 0 "$films/once.mp4"
    make_film -stream_loop 2 -i "$films/once.mp4" -map 0 -c copy -write_tmcd 0 "$films/h264.mp4"
    make_film -ss 60 -t 60 -i "$source" -map 0:v -map 0:a -c:v libx265 -preset veryfast -b:v 12M \
        -x265-params log-level=error -tag:v hvc1 -c:a copy -write_tmcd 0 "$films/minute.mp4"
    make_film -stream_loop 10 -i "$films/minute.mp4" -map 0 -c copy -write_tmcd 0 "$films/hevc.mp4"
    make_film -ss 60 -t 5 -i "$source" -map 0:v -map 0:a -c copy -write_tmcd 0 "$films/clip-h264.mp4"
    # bitexact: Matroska gets random IDs otherwise, and the damage would hit other bytes in each build
    make_film -i "$films/clip-h264.mp4" -map 0 -c copy -fflags +bitexact "$films/clip-h264.mkv"
    make_film -i "$films/clip-h264.mp4" -map 0 -c copy "$films/clip-h264.ts"
    make_film -t 5 -i "$films/minute.mp4" -map 0 -c copy -write_tmcd 0 "$films/clip-hevc.mp4"
    rm "$films/once.mp4" "$films/minute.mp4"
    touch "$films/ready"
fi

# The folders of the ffmpeg versions, oldest first.
tools=("$(dirname "$(command -v ffmpeg)")")
for build in "${newer[@]}"; do
    read -r archive archive_sum <<<"$build"
    folder=.tmp/ffmpeg/$(basename "$archive" .tar.xz)
    if [ ! -e "$folder/ready" ]; then
        if [ "$(free_gb)" -lt 11 ]; then
            echo "only $(free_gb) GB free, an ffmpeg needs up to 1 GB and 10 GB are to stay free"
            exit 1
        fi
        mkdir -p "$folder"
        curl -fsSL -o "$folder/build.tar.xz" "$builds/$archive"
        echo "$archive_sum  $folder/build.tar.xz" | sha256sum -c -
        tar -xJf "$folder/build.tar.xz" -C "$folder" --strip-components=2 --wildcards \
            '*/bin/ffmpeg' '*/bin/ffprobe'
        rm "$folder/build.tar.xz"
        touch "$folder/ready"
    fi
    tools+=("$folder")
done
version() { "$1/ffmpeg" -version | sed -nE '1s/^ffmpeg version n?([0-9]+(\.[0-9]+)*).*/\1/p'; }

cargo build --release --locked

load() { cut -d' ' -f1 /proc/loadavg; }
# A build or another program leaves the load up for a minute or two; measuring before it falls
# measures them too.
until awk -v l="$(load)" -v c="$calm" 'BEGIN { exit !(l < c) }'; do
    echo "load $(load), waiting until it is below $calm"
    sleep 15
done

rm -rf "$work"
mkdir -p "$work"
started_at=$(date '+%Y-%m-%d %H:%M')
load_before=$(uptime | xargs)

# The folders a step starts from: a fresh hard link of the film, alone or with the sidecar kept.
new_film() {
    rm -rf "$work/film"
    mkdir -p "$work/film"
    ln "$films/$film" "$work/film/"
}
known_film() { new_film; cp "$work/$film.reel" "$work/film/"; }
# A film checked long ago, so the default interval of 30 days makes it due for bitrot.
bitrot_due() {
    known_film
    sed -i "s/at: '[^']*'/at: '2000-01-01T00:00:00Z'/" "$work/film/$film.reel"
}

declare -A took spread
# Runs SETUP then COMMAND, COUNT times; keeps the median time and the range under KEY.
measure() {
    local key=$1 count=$2 setup=$3 started ended
    shift 3
    : >"$work/times"
    for _ in $(seq "$count"); do
        $setup
        started=$(date +%s.%N)
        "$@" >"$work/last.log" 2>&1 || { cat "$work/last.log"; exit 1; }
        ended=$(date +%s.%N)
        awk -v a="$started" -v b="$ended" 'BEGIN { printf "%.4f\n", b - a }' >>"$work/times"
    done
    took[$key]=$(sort -g "$work/times" | awk '{ v[NR] = $1 } END { print v[int((NR + 1) / 2)] }')
    spread[$key]="$(sort -g "$work/times" | head -1) – $(sort -g "$work/times" | tail -1)"
    echo "$key: ${took[$key]} s (${spread[$key]})"
}
# A tool that found something in the intact film would time something else than a full read.
silent() { [ ! -s "$work/last.log" ] || { cat "$work/last.log"; exit 1; }; }

for kind in h264 hevc; do
    film=$kind.mp4
    cat "$films/$film" >/dev/null
    for tool in "${tools[@]}"; do
        v=$(version "$tool")
        measure "${kind}_decode_$v" "$full_runs" true \
            "$tool/ffmpeg" -v error -nostdin -i "$films/$film" -map 0 -f null -
        silent
        measure "${kind}_copy_$v" "$runs" true \
            "$tool/ffmpeg" -v error -nostdin -i "$films/$film" -map 0 -c copy -f null -
        silent
        measure "${kind}_ffprobe_$v" "$runs" true "$tool/ffprobe" -v error -print_format json \
            -show_format -show_streams -show_chapters "$films/$film"
    done
    measure "${kind}_full" "$full_runs" new_film "$reel" check --level full "$work/film"
    measure "${kind}_structure" "$runs" new_film "$reel" check --level structure "$work/film"
    cp "$work/film/$film.reel" "$work/"
    measure "${kind}_facts" "$runs" new_film "$reel" check --level changed "$work/film"
    measure "${kind}_bitrot" "$runs" bitrot_due "$reel" check --level bitrot "$work/film"
    measure "${kind}_known" "$runs" known_film "$reel" check --level changed "$work/film"
done
rm -rf "$work/film"
load_after=$(uptime | xargs)

binaries=()
for tool in "${tools[@]}"; do binaries+=("$(version "$tool")=$tool/ffmpeg"); done
python3 scripts/bench-damage.py "$reel" "$(IFS=,; echo "${binaries[*]}")" "$work/damage" "$cases" \
    "$films"/clip-* >"$work/damage.md"

human() {
    awk -v s="$1" 'BEGIN {
        if (s < 1) printf "%.0f ms\n", s * 1000
        else if (s < 10) printf "%.2f s\n", s
        else printf "%.1f s\n", s
    }'
}
# One question: the time of reel, then each ffmpeg with its time and how many times longer it took.
row() {
    local ours=${took[$3]} tool theirs
    printf '| %s | `%s` | %s |' "$1" "$2" "$(human "$ours")"
    for tool in "${tools[@]}"; do
        theirs=${took[$4_$(version "$tool")]}
        printf ' %s, **%s** |' "$(human "$theirs")" \
            "$(awk -v a="$theirs" -v b="$ours" 'BEGIN { printf "%.1fx", a / b }')"
    done
    echo
}
about() {
    printf '%s, %s' "$(awk -v b="$(stat -c %s "$films/$1")" 'BEGIN { printf "%.2f GB", b / 1e9 }')" \
        "$(ffprobe -v error -show_entries format=duration -of csv=p=0 "$films/$1" \
            | awk '{ printf "%.0f minutes", $1 / 60 }')"
}

report() {
    local commit kind key tool
    commit=$(git rev-parse --short HEAD)
    [ -z "$(git status --porcelain -- src Cargo.toml Cargo.lock)" ] || commit+=" with local changes"
    cat <<EOF
# Benchmark: reel against ffmpeg

Run of $started_at on commit \`$commit\`, made with \`make bench\` (\`scripts/bench.sh\`).

| | |
|---|---|
| Machine | $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs), $(nproc) cores, $(awk '/MemTotal/ { printf "%.0f GB", $2 / 1048576 }' /proc/meminfo) RAM, Linux $(uname -r) |
| Load before | \`$load_before\` |
| Load after | \`$load_after\` |
| ffmpeg | $(for tool in "${tools[@]}"; do "$tool/ffmpeg" -version | head -1 | cut -d' ' -f3; done | paste -sd, | sed 's/,/, /g'); the first as installed, the others [static builds](https://github.com/BtbN/FFmpeg-Builds) |
| Film | [Big Buck Bunny]($url), © 2008 Blender Foundation, www.bigbuckbunny.org, [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/) |
| H.264 | $(about h264.mp4): the film as published, three times in a row, 720p with AAC 5.1 |
| HEVC | $(about hevc.mp4): one minute of it, encoded with x265 at 12 Mbit/s, eleven times in a row |
| Runs | median of $runs, of $full_runs where every frame is read |
| Cache | warm: the film lies in the page cache |

## Speed

Each row sets a check of a film new to reel against the ffmpeg call that looks equally deep. Both are
timed as whole commands, from start to end; the factor says how many times longer ffmpeg takes.

- Is every frame intact? \`ffmpeg -i FILM -map 0 -f null -\`
- Is the structure intact? \`ffmpeg -i FILM -map 0 -c copy -f null -\`
- What is in the film? \`ffprobe\`
EOF
    for kind in h264 hevc; do
        cat <<EOF

### $([ "$kind" = h264 ] && echo H.264 || echo HEVC)

| Question | reel | |$(for tool in "${tools[@]}"; do printf ' ffmpeg %s |' "$(version "$tool")"; done)
|---|---|---:|$(for tool in "${tools[@]}"; do printf -- '---:|'; done)
EOF
        row "Is every frame intact?" "reel check --level full" "${kind}_full" "${kind}_decode"
        row "Is the structure intact?" "reel check" "${kind}_structure" "${kind}_copy"
        row "What is in the film?" "reel check --level changed" "${kind}_facts" "${kind}_ffprobe"
        cat <<EOF

A film reel already knows, for which ffmpeg has no counterpart: \`--level bitrot\` reads it against
its checksum in $(human "${took[${kind}_bitrot]}"), \`--level changed\` sees that it is unchanged in $(human "${took[${kind}_known]}").
EOF
    done
    cat <<'EOF'

## Findings

EOF
    cat "$work/damage.md"
    cat <<'EOF'

## Limits

- ffmpeg builds every picture and all sound; reel reads every syntax element and builds nothing.
  That is where the speed comes from, and why reel cannot see a picture that is valid but wrong.
- `reel check` does more than `-c copy`: it reads the headers of every slice and takes a checksum.
- reel reads H.264, HEVC and AAC to the last syntax element. ffmpeg decodes many more codecs; tracks in those
  reel reports as not fully checked.

## All times

| Step | Median | Fastest – slowest, in seconds |
|---|---:|---|
EOF
    for key in $(printf '%s\n' "${!took[@]}" | sort); do
        echo "| \`$key\` | $(human "${took[$key]}") | ${spread[$key]} |"
    done
}

mkdir -p docs/bench
report_file=docs/bench/$(date +%F).md
copy=1
while [ -e "$report_file" ]; do
    copy=$((copy + 1))
    report_file=docs/bench/$(date +%F)-$copy.md
done
report >"$report_file"
cat "$report_file"
echo "report: $report_file"
