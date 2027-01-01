# Commands

What each command does, with its defaults and limits. The single options are listed by `reel --help` and
`reel COMMAND --help`; the keys of the configuration are under [Configuration](configuration.md), the form
of the output under [Output](output.md).

| Command | Does |
|---|---|
| [`run`](#reel-run) | everything due, in one run: check, heal, chapters |
| [`status`](#reel-status) | say how the collection stands, without reading a video file |
| [`browser`](#reel-browser) | show the collection as a page in the browser |
| [`review`](#reel-review) | present the waiting copies, one by one |
| [`show`](#reel-show) | show everything about one video file |
| [`undo`](#reel-undo) | take back the last change in a video file |
| [`check`](#reel-check) | only check |
| [`chapters`, `repair`](#reel-chapters-and-reel-repair) | only write chapters, only heal |

`check`, `chapters`, `repair` and `run` also take a single video file instead of a folder.

## Exit codes

The same for every command:

| Code | Means |
|---|---|
| `0` | nothing new |
| `1` | have a look: a new finding or a newly waiting copy |
| `2` | the command failed (configuration, lock, disk, no `.reel/`, no terminal, stopped with Ctrl-C) or was called wrong |

What is "new" depends on the command:

- `run`, `chapters`, `repair`: a finding of this run, or a copy it created that waits for `reel review`.
  Chapters and repairs written into the original are done and cause no `1`.
- `check`: a finding of this run.
- `review`: a copy that was turned down.
- `status`, `show`: these write nothing. Here `1` means that something needs you: a damaged video file, an
  unusable sidecar or, for `status`, a waiting copy.
- `undo` ends with `0` or `2`, also when there is no way back.
- `browser` ends with `0` when you stop it with Ctrl-C, and with `2` when it cannot start.

Old findings cause no `1` in `run`, `chapters`, `repair`, `check` and `review`. A run with `--dry-run`
records nothing and therefore never ends with `1`. Reaching the end of the budget is not an error.

## reel run

`reel run [PATH]` is the one command for cron or a systemd timer. For each video file it first checks, then heals,
then writes chapters. Without PATH it takes the collection around the current folder.

| Option | Values | Default |
|---|---|---|
| `--check` | `off`, `changed`, `bitrot`, `structure`, `full` | everything due up to `full` |
| `--chapters` | `off`, `in-place`, `copy` | `in-place` |
| `--repair` | `off`, `in-place`, `copy` | `copy` |
| `--budget` | a duration such as `2h` | no limit |
| `--jobs` | number of video files per disk | one per core |
| `--priority` | `low`, `normal` | `low` |
| `--ext` | an extension, repeatable | `mp4` |
| `--dry-run` | show the plan only, write nothing | |
| `--yes` | do not ask, not even in the first run | |
| `--json` | print the report as JSON to stdout, everything else to stderr | |

The first seven have a key of the same name in [`.reel/config.toml`](configuration.md); the option wins.

**Chapters:** A video file with a finding gets none. If it was healed in the original, it gets them in the same
run; if its repair waits as a copy, only after `reel review`.

**Priority:** With `low` a run lets others go first: processor at `nice` 19, disk at the lowest step of best
effort (like `ionice -c2 -n7`). It still uses an idle machine fully. On systems without I/O priority only
`nice` applies. Commands called by hand, such as `check`, run at normal priority.

**Copies:** The run measures new copies right away (`structure`), so that `review` offers them. A later run or
`check` never checks a waiting copy deeper than `structure`, and not again as long as it does not change.

**Old originals:** `run` deletes originals in `.reel/originals/` that have waited longer than
`keep-originals`, and says so. Their way back in `undo` goes with them, and every older one that led only
through them.

**First line:** It names every setting and where it comes from (`option`, `config`, `default`), what changes
the originals, the way back `reel undo FILE`, the estimate and the end of the budget.

**First run:** If there is no `.reel/` yet, the run shows the plan and asks `[y/N]`. Without a terminal and
without `--yes` it writes nothing and says how to begin.

**Lock:** `.reel/lock` keeps a second run out. If a run ended without cleaning up, the next one takes over its
lock and says so.

**Stopping:** Ctrl-C and SIGTERM end the run within seconds, even in the middle of a long check. The video file it
was working on gets no entry, and the next run checks it again. A change to an original is either complete, with
its way back in the sidecar, or taken back; a half-written copy is deleted.

**Report:** Every run stores its report as JSON in `.reel/reports/`.

## reel check

`reel check --level LEVEL PATH` knows four levels; each finds what the one before it finds, and more:

| Level | Reads | Finds |
|---|---|---|
| `changed` | size and mtime | changed and new video files; measures nothing |
| `bitrot` | the whole file, as fast as the disk | bit rot: content that differs from the checksum although size and mtime stayed the same |
| `structure` (default) | container, NAL structure, parameter sets, headers of every slice and every audio frame | damaged wrapping, broken headers |
| `full` | every slice and every frame down to the last syntax element | most bit errors in picture and sound |

### What is not checked

`structure` and `full` read only tracks in H.264, HEVC and AAC; what `full` finds there compared with ffmpeg
is under [Speed](speed.md#damage-found). Tracks in other codecs (such as MPEG-2, MPEG-4 Part 2, AC-3, E-AC-3,
DTS, MP3) are covered only by the check of their container and by the checksum over the whole file. AVI and
WMV reel cannot read at all; there only the checksum remains.

A video file with such a track or in such a container is listed in the summary under `⚠ not fully checked`, in later
runs too, and not under `checked` or `unchanged`. Only a `bitrot` comparison, which covers the whole file, also
counts it under `checked (bitrot)`. The sidecar names the tracks or the container under `health.unchecked`. It
is not a finding and never causes a `1`; more under
[About the check levels](check-levels.md#what-the-levels-do-not-check).

### Checksum

`structure` and `full` take a checksum of the content (xxh3, 128 bits) in the same pass and store it in the sidecar
under `file.checksum`. After that, `bitrot` needs only one read without decoding for this video file. A video file
without a checksum gets one in the next run from the level `bitrot` up.

### What is due

A check covers what is due up to the level asked for. Each level includes the ones before it, so `structure`
also covers the `bitrot` comparisons that are due. Due are:

- a video file never checked or changed since,
- a video file never checked at one of the levels,
- a video file whose last check at a level is older than `[intervals]`.

If several levels are due, the deepest one applies. Everything else costs only a `stat` and reading the sidecar
(10,000 unchanged video files in 1.5 s). The order is: never checked, then changed, then those whose last check is
longest ago.

If a check that is due again is shallower than the last one (`structure` on a video file checked with `full`) and
finds nothing, the deeper entry stays, and only a line in `history` is added. Why these defaults:
[About the check levels](check-levels.md).

### Budget

`--budget DURATION` (`2h`, `90m`, `1h30m`; otherwise `budget` from the configuration) ends a run at a clean
point:

- reel starts no further video file once the budget is used up or the estimate for the next one no longer fits. The
  estimate is the video file's size times the pace of the checks measured so far at its level.
- Video files running at the same time share what is left: a new one starts only if it fits in together with the
  estimate for those still running.
- If a check is still running when the budget ends, reel stops it. The video file gets no entry and is due again in
  the next run.
- The first video file of a run always starts and is not stopped, so that even a video file that takes longer than
  the whole budget gets through once.

The next run goes on where this one ended. `--dry-run` ignores the budget.

```
· budget 2 h 0 min (config) · 1000 video files due
✓ Videos/a.mp4  healthy (full check)
…
· budget 2 h 0 min (config) reached · 716 video files still due – the next run goes on
✓ Checked 4180 video files (full) in 1 h 58 min

  ✓ checked (full)                    284
  · still due – the next run goes on  716
  · unchanged                        3180

Next: reel check --level full /srv/videos  (716 video files still due)
```

## reel status

`reel status [PATH]` says how the collection stands, from the sidecars and one `stat` per video file, without
reading a video file (10,000 video files in about half a second). Without PATH it takes the collection the current
folder is in, found by its `.reel/`.

```
✗ Videos/b.mp4  [h264] Invalid NAL unit size (2147483647 > 3061).
· 1 old original in .reel/originals/ · 1.35 GB · the first expires 2027-01-22 (keep-originals 30d), then reel run deletes it
· 812 video files (1.10 TB) still need a full check · about 30 h 10 min, 16 runs at budget 2 h 0 min (config)
✓ Read the sidecars of 4180 video files in 0.4 s

  ✗ damaged                                          1
  ! waiting copies                                   3
  ⚠ not fully checked                              385
  · without chapters                                14
  · full check due                                 812
  · no checksum yet (taken by the next check)       812
  · old originals                                    1
  ✓ healthy                                       3794

Next: reel show /srv/videos/Videos/b.mp4  (1 video file needs you)
```

From top to bottom:

- The damaged video files with their first finding, the newest first. Ten are listed and the rest counted; `-v`
  lists all.
- Space and expiry of the old originals in `.reel/originals/`.
- How long the `full` check still takes, and how many runs at the `budget` of the configuration, estimated from
  the `full` checks measured so far (`health.seconds`).
- The summary with at most one next step. For new or changed video files it is `reel run --budget 2h`:
  the run ends after two hours and the next one goes on, without the option it ends when all is done. If the
  configuration has a `budget` of its own, the option is left out; with `check = "off"` it is `reel check`.

What the lines of the summary mean:

- **`healthy`** holds only what is completely checked.
- **`⚠ not fully checked`** counts video files without a finding that have a picture or sound track or a container
  reel cannot check; `-v` names each one with what is missing.
- **`full check due`** counts video files already checked that were never checked with `full` or whose last `full`
  check is older than `[intervals]`. `reel check` follows the same rule. Changed video files and video files never
  checked have lines of their own.
- **`! checked by an older reel`** counts video files last checked by a version of reel that found less. You do not
  have to do anything: the next `reel run` checks them again by itself, with a `budget` spread over several runs. If
  such a check had a finding, the video file still counts as `damaged`, with the note `checked by an older reel` and
  exit code `1`, until it is checked again. If the video file has changed since, it is listed under `changed since
  the check`.

  To do it at once, use `reel check --level full`. Without `--level full`, `reel check` goes only as far as
  `structure`, even if the old check was `full`; the video file is then listed under `full check due`.

`--json` prints the same overview as one JSON object:

| Key | Content |
|---|---|
| `headline`, `next` | the first line of the summary and the next step |
| `rows` | every line, also those with `0`, each with `mark`, `label`, `count` |
| `findings` | every video file that needs you, with `file`, `mark`, `finding`, `at` |
| `full_check` | `files`, `bytes`, `seconds`, `runs` |
| `old_originals` | `count`, `bytes`, `first_expires` |

## reel browser

`reel browser [PATH]` serves a page that shows how the collection stands, and prints its address, by default
`http://127.0.0.1:7335`. It runs until you stop it with Ctrl-C. Like `status` it reads only the sidecars, and
it changes nothing: whatever there is to do, the page gives you as a command for the terminal. Without PATH it
takes the collection around the current folder.

| Option | Values | Default |
|---|---|---|
| `--port` | port to serve the page on; `0` takes any free one | `7335` |
| `--host` | IP address to serve the page on | `127.0.0.1` |
| `--ext` | an extension, repeatable | `mp4` |

**Port in use:** reel names the next free one and asks `Use 7336? [Y/n]`. Without a terminal it stops with exit
code `2` and prints the command with the free port.

**Who can read the page:** With the default only this machine. `--host 0.0.0.0` lets in every machine that
reaches this one over the network, for example when reel runs on a NAS. There is no password and no encryption:
each of them can read the names, the folders and the findings of all video files. reel says so when it starts.
Do not open the port to the internet.

The page has two views:

- **Overview:** The ring shows the states that [`reel status`](#reel-status) counts, the thin ring inside it when
  the files were last checked. Small slices are drawn wider than their share, so that a single damaged file can be
  seen; the numbers beside the ring are exact. Around it are the files that need you, the last 30 runs from
  `.reel/reports/` and the next step. A click on a state or an age opens the list with this filter.
- **Video files:** The list, with a search over folder and name and filters by state, last check and, if there is
  more than one, file type. Each filter says how many files it would show. A click on a file opens what
  [its sidecar](sidecar.md) holds. View, filters and file are in the address, so you can bookmark them.

![The list of video files, with filters on the left and the details of a damaged file on the right](../images/browser-files.png)

The page renews itself every 60 seconds, every 10 during a run, and only while its tab is visible. It recognises
a run only on the machine that serves the page, not one that checks the same collection from another machine.

## reel show

`reel show FILE` shows everything about one video file. It writes nothing, not even a sidecar.

At the top is the state from the sidecar, with level and time of the check:

| State | Means |
|---|---|
| `✓ healthy` | checked, no finding |
| `⚠ not fully checked` | no finding, but tracks or a container reel cannot check |
| `✗ damaged` | every message, and whether `reel repair` knows a remedy for it |
| `! checked by an older reel` | no finding, but checked by an older version of reel |
| `! not checked` | the sidecar is missing, broken or belongs to another file; the next step is `reel check` for the video file's folder |

Below that: duration, picture, size, tracks, chapters and the age of the checksum; what reel changed in the video
file (`chapters`, `repair`); the ways back, oldest first, the last one being that of the next `reel undo FILE`; and
the last five lines of `history`.

After that `reel show FILE` checks the video file as `check --level full` does and lists every message under its
track, with the presentation time of the sample it came from. `--no-check` leaves this out and does not read
the video file.

- What the container says about itself (`[mpegts] Packet corrupt …`, `[matroska,webm] …`, `partial file`,
  `timescale not set`) belongs to no sample. It is listed first, under `container`, with `?` as its time.
- A message about a cover picture is listed under its track, also with `?`.
- The time counts from the start of the video file: in MP4 before any edit list (up to a few frames later than in
  ffmpeg), in a transport stream from the earliest first PTS. There, the sample is the whole PES packet.

## reel review

`reel review [PATH]` presents the waiting copies from `.repair/` and `.chapters/` one after the other, for each
video file first the repaired one, then the one with chapters, and asks `Replace the video file with the repaired
copy? [y/N]`. Only `y` replaces; Enter leaves the copy waiting. Without PATH it takes the collection around the
current folder.

**An accepted copy replaces the video file for good.** reel keeps no old original here, and `reel undo` does not
bring it back.

- Only a copy that `reel check` has measured without a finding, and that is the same video file (codec, picture
  size, tracks, duration), is offered.
- If a video file has two copies and you accept one, the other is out of date. reel removes it and names
  `reel chapters` or `reel repair` as the next step, which write it anew.
- Without a terminal `review` stops. `--all` accepts all checked copies without asking and also runs from cron.
- The sidecar of the copy becomes that of the video file. The video file's `history` goes on in it, with a line
  `did: review` and `took: repair` or `took: chapters`.

## reel undo

`reel undo FILE` takes back the last change reel made in this video file; called again, the one before it. What the
way back is made of is under [Changes in the original](changes-in-the-original.md).

- `--dry-run` says what would happen and writes nothing.
- `--forget` gives up every way back of this video file instead and deletes its old originals in `.reel/originals/`.

## reel chapters and reel repair

`reel chapters PATH` gives every video file without chapters a mark every five minutes, in the video file itself or,
with `--copy`, in a copy. `reel repair PATH` heals video files whose finding reel knows a remedy for, as a copy or,
with `--in-place`, in the video file's place. How both work in the original and what is checked along the way:
[Changes in the original](changes-in-the-original.md).

`repair` can only repack MP4 so far. A video file in Matroska or in a transport stream is reported as a finding and
left alone.

Both touch only video files whose sidecar says what they are now. A video file that was never checked, or has
changed since its check, is named with a yellow `!` and the command that checks it. The summary counts it under `to
check first`, and the next step is `reel check`:

```
! a.mp4  changed since its last check · first: reel check /srv/videos/a.mp4
```

Video files reel cannot check completely count under `⚠ not fully checked` here and in `reel review`, too. AVI and
WMV files stay unchanged.
