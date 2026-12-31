#!/usr/bin/env python3
"""Damages films on purpose and counts what ffmpeg and reel report, as a Markdown section.

bench-damage.py REEL VERSION=FFMPEG[,VERSION=FFMPEG...] WORK CASES FILM...

Every damaged film comes from a seed made of film, kind and number, so each run bends the same bytes.
"""

import random
import re
import shutil
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def flip_bit(data, rng):
    data[rng.randrange(len(data))] ^= 1 << rng.randrange(8)


def overwrite(data, rng):
    at = rng.randrange(len(data) - 16)
    data[at : at + 16] = rng.randbytes(16)


def zero_block(data, rng):
    at = rng.randrange(len(data) // 4096) * 4096
    data[at : at + 4096] = bytes(len(data[at : at + 4096]))


def lose_bytes(data, rng):
    at = rng.randrange(len(data) - 1000)
    del data[at : at + 1000]


def cut_off(data, rng):
    del data[rng.randrange(len(data) // 10, len(data) - 1000) :]


KINDS = {
    "one bit flipped": flip_bit,
    "16 bytes overwritten": overwrite,
    "4 kB block zeroed": zero_block,
    "1000 bytes missing": lose_bytes,
    "end cut off": cut_off,
}


def ffmpeg(binary, film, *options):
    """The first line ffmpeg says, empty if nothing."""
    # warnings count: ffmpeg gives some damage no more than that
    call = [binary, "-v", "warning", "-nostdin", "-i", film, "-map", "0", *options, "-f", "null", "-"]
    run = subprocess.run(call, capture_output=True)
    # ffmpeg 9 says of every Matroska film that it drops the DURATION tag, damaged or not
    said = [
        line
        for line in run.stderr.decode(errors="replace").strip().splitlines()
        if "Discarding stream metadata" not in line
    ]
    # without the address ffmpeg puts behind a name, which differs from run to run
    return re.sub(r" @ 0x[0-9a-f]+", "", said[0]) if said else f"exit {run.returncode}" * (run.returncode != 0)


def reel(binary, film, level):
    call = [binary, "check", "--level", level, "--ext", film.suffix[1:], film.parent]
    run = subprocess.run(call, capture_output=True, text=True)
    if run.returncode not in (0, 1):
        sys.exit(f"{film}: reel ended with {run.returncode}\n{run.stdout}{run.stderr}")
    film.with_name(film.name + ".reel").unlink(missing_ok=True)
    return run.returncode == 1


def main():
    binary, work, cases = sys.argv[1], Path(sys.argv[3]), int(sys.argv[4])
    ffmpegs = dict(pair.split("=", 1) for pair in sys.argv[2].split(","))
    films = [Path(name) for name in sys.argv[5:]]
    copies = [f"ffmpeg {version} -c copy" for version in ffmpegs]
    decodes = [f"ffmpeg {version} decode" for version in ffmpegs]
    checks = ["reel structure", *copies, "reel full", *decodes]

    def judge(film):
        found = {"reel structure": reel(binary, film, "structure"), "reel full": reel(binary, film, "full")}
        for copy, decode, tool in zip(copies, decodes, ffmpegs.values()):
            found[copy] = ffmpeg(tool, film, "-c", "copy")
            found[decode] = ffmpeg(tool, film)
        return found

    def case(film, kind, number):
        folder = work / f"{film.name}-{kind}-{number}".replace(" ", "-")
        folder.mkdir(parents=True)
        bent = folder / film.name
        data = bytearray(film.read_bytes())
        if kind:
            KINDS[kind](data, random.Random(f"{film.name} {kind} {number}"))
        bent.write_bytes(data)
        found = judge(bent)
        shutil.rmtree(folder)
        return found

    for film in films:
        reported = {check: said for check, said in case(film, "", 0).items() if said}
        if reported:
            sys.exit(f"{film}: the intact film is reported: {reported}")

    jobs = [(film, kind, number) for film in films for kind in KINDS for number in range(cases)]
    # a check uses several cores of its own
    with ThreadPoolExecutor(3) as pool:
        results = list(zip(jobs, pool.map(lambda job: case(*job), jobs)))

    def row(name, picked):
        counts = [sum(bool(found[check]) for found in picked) for check in checks]
        print(f"| {name} | {len(picked)} | " + " | ".join(map(str, counts)) + " |")

    def table(title, names, member):
        print(f"| {title} | Films | " + " | ".join(checks) + " |")
        print("|---|---:|" + "---:|" * len(checks))
        for name in names:
            row(name, [found for job, found in results if member(job) == name])
        row("**all**", [found for _, found in results])
        print()

    print(f"{len(films)} clips of five seconds, each damaged {len(KINDS)} ways at {cases} places, the same")
    print("in every run. The numbers say how many of the damaged films each check reports; warnings of")
    print("ffmpeg count. All checks are silent on the intact clips.\n")
    table("Damage", KINDS, lambda job: job[1])
    table("Clip", [film.name for film in films], lambda job: job[0].name)

    for ours, theirs, call in (("reel structure", copies, "ffmpeg -c copy"), ("reel full", decodes, "ffmpeg decode")):
        missed = [(job, found) for job, found in results if not found[ours] and any(found[t] for t in theirs)]
        more = sum(bool(found[ours]) and not any(found[t] for t in theirs) for _, found in results)
        print(f"- `{ours}` against `{call}`: {more} films only reel reports,")
        print(f"  {len(missed)} only ffmpeg reports, in at least one version" + (":" if missed else "."))
        for (film, kind, number), found in missed:
            versions = [version for version, check in zip(ffmpegs, theirs) if found[check]]
            said = next(found[check] for check in theirs if found[check])
            print(f"  - {film.name}, {kind}, number {number}, ffmpeg {', '.join(versions)}: `{said}`")
    neither = sum(not found["reel full"] and not any(found[t] for t in decodes) for _, found in results)
    print(f"- {neither} damaged films neither `reel full` nor any `ffmpeg decode` reports: the bytes")
    print("  changed, but what they say is still valid.")


main()
