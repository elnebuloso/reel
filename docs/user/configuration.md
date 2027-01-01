# Configuration

The rules of a collection are in `.reel/config.toml` in its root folder. reel looks for `.reel/` from the given PATH
upwards, the way git looks for `.git/`: a single folder or video file below the root also gets the configuration of
its collection. Without the file the defaults apply.

Every key is named like the option of `reel run`. An option on the command line wins over the file
(`reel check --level full` beats `check = "structure"`).

```toml
# Files with these extensions are the video files of the collection, with or without a dot, in upper or
# lower case. --ext replaces the whole list. Default: only mp4.
ext = ["mp4", "mkv"]

# Check level of a run: off, changed, bitrot, structure or full. Default: full for reel run,
# structure for reel check.
check = "structure"

# After this long a run starts no further video file; the next one goes on. Without it: no limit.
# A duration such as 90m, 2h, 1h30m or 90d.
budget = "2h"

# How many video files reel checks at once from one disk. Default: one per core of the machine.
jobs = 4

# low: reel run leaves processor and disk to all other programs first and takes what they leave
# over; normal: like any program. Default: low.
priority = "low"

# Chapters and repair: off, in-place (in the original) or copy (a copy to look at). Default:
# in-place for chapters, copy for repair.
chapters = "copy"
repair = "copy"

# Recipes that repair may use in the original. Default: those that only touch the wrapping.
in-place-recipes = ["timescale not set", "edit list", "[mjpeg] EOI missing"]

# This much space stays free on the disk when reel writes a copy. Default: 10GB.
keep-free = "10GB"

# How long an old original from `repair --in-place` stays in .reel/originals/ before reel run
# deletes it. Default: 30d.
keep-originals = "14d"

# When a video file already checked is due again at a level. Default: bitrot every 30 days, structure
# and full only once the video file changes. In TOML a table comes last: whatever follows it belongs
# to it.
[intervals]
bitrot = "30d"
full = "365d"
```

A typing error stops the command before it writes anything, and names the line and a suggestion:

```
✗ /srv/videos/.reel/config.toml:9: unknown key `chapter` — did you mean `chapters`?
```

## Which command reads which key

| Command | Keys |
|---|---|
| `run` | all |
| `check` | `ext`, `check`, `budget`, `jobs`, `intervals` |
| `chapters` | `ext`, `chapters`, `keep-free` |
| `repair` | `ext`, `repair`, `keep-free`, `in-place-recipes` |
| `status`, `browser` | `ext`, `budget`, `intervals`, `keep-originals` |
| `review` | `ext` |

## Notes on single keys

- **`ext`:** A video file you name yourself is taken with any extension. If you remove an extension, reel no longer
  sees its video files; their sidecars stay and count again as soon as the extension is back.
- **`chapters`, `repair`:** `in-place` works like `reel chapters --in-place` and `reel repair --in-place`;
  `--copy` still writes a copy.
- **`off`** applies only to `reel run`. With `check = "off"`, a `reel check` called by hand checks with
  `structure`. With `chapters = "off"` or `repair = "off"`, `reel chapters` or `reel repair` called by hand write
  a copy.
